# How other languages handle these decisions

Finch's most useful comparisons involve programs that look similar
and behave differently. Consider two sources. One has produced `1`
and stays open without producing anything else. The other has `10`
ready. What should the consumer see?

| Operation | What the consumer can see before the first source ends |
| --- | --- |
| [Python `itertools.chain`](https://docs.python.org/3/library/itertools.html#itertools.chain) | Only `1`. The second traversal has yet to start. |
| [Python `zip`](https://docs.python.org/3/library/functions.html#zip) | One pair, `(1, 10)`. Another pair requires another left item. |
| [Kotlin Flow `merge`](https://kotlinlang.org/api/kotlinx.coroutines/kotlinx-coroutines-core/kotlinx.coroutines.flow/merge.html) | Both items, in either order. Collection is concurrent. |
| [Python `heapq.merge`](https://docs.python.org/3/library/heapq.html#heapq.merge) | With ascending inputs, `1`. The next left value might precede `10`. |

The [Finch design](merge.md#chain-zip-and-merge) uses `merge` for independent
live events. It also proposes rotating between ready readers. Kotlin's
contract supplies no such fairness guarantee. A test with two finite
arrays can miss this distinction entirely.

The comparisons below inform [decisions](decisions.md) and suggest
[acceptance tests](plan.md). They describe other systems' contracts
and implementation techniques. Finch has no measured results yet.

- [Iteration and concurrency](#iteration-and-concurrency) covers
  early exit, failure timing, locks, service calls and pool exhaustion.
- [Values and interfaces](#values-and-interfaces) covers copies,
  error conversion, trait inference, serialization and Unicode.
- [Memory, scheduling and native code](#memory-scheduling-and-native-code)
  covers sharing, reference counts, cycles, blocked workers and the
  boundary between Finch, Rust and Cranelift.

## Iteration and concurrency

### Single-pass inputs

[Swift's `Sequence`](https://github.com/swiftlang/swift/blob/main/stdlib/public/core/Sequence.swift)
leaves the behavior of a second traversal up to the source.
[Go's `iter` package](https://pkg.go.dev/iter#hdr-Single_Use_Iterators)
asks authors to document single-use iterators. The Go
[pipeline example](https://go.dev/blog/pipelines) also shows why two
workers reading a queue divide its work.

**Finch decision.** Skip the extra marker on [merge inputs](iteration.md#which-sources-can-open-independent-readers).
Two aliases of a consuming queue have the same types as handles to two
separate queues. Test both cases. A third case, two subscriptions to a
broadcast feed, should deliver the same event to both subscribers.

### Who cleans up on an early break?

[Go `iter.Pull`](https://pkg.go.dev/iter#Pull) gives the caller a stop
function to invoke on early exit. Python offers
[`contextlib.aclosing`](https://docs.python.org/3/library/contextlib.html#contextlib.aclosing)
for deterministic cleanup of an async generator. The
[C# specification](https://learn.microsoft.com/en-us/dotnet/csharp/language-reference/language-specification/statements#1395-the-foreach-statement)
includes disposal in the expansion of a loop over a disposable enumerator.

**Finch decision.** Let [`for`](iteration.md#where-the-loop-scope-comes-from)
own the scope for its producers. Release the loop's cursor reference
on exit. A [saved cursor](iteration.md#single-pass-sources-and-resource-cleanup)
keeps its position. An explicit cursor takes its scope from the caller.
Test cancellation *during* `cursor(in:)` after a producer has
started but before a cursor exists. The scope must already be armed.
A cleanup strategy based solely on dropping the cursor misses this case.

### Where buffering changes behavior

Kotlin Flow's [`buffer`](https://kotlinlang.org/api/kotlinx.coroutines/kotlinx-coroutines-core/kotlinx.coroutines.flow/buffer.html)
suspends a fast emitter by default. Its
[`conflate`](https://kotlinlang.org/api/kotlinx.coroutines/kotlinx-coroutines-core/kotlinx.coroutines.flow/conflate.html)
lets later values displace earlier ones. Adjacent operators can share
one channel with a combined policy.

**Finch consequence.** [`buffer(capacity:)`](flows.md#buffering-and-slow-consumers)
reserves space before pulling. This matters when a read charges a fee
or acknowledges a delivery. With capacity two and a paused consumer,
count reads started as well as items waiting. Before combining two
stages in the optimizer, check which reads happen and which items
can disappear. A final output comparison alone misses extra reads.

### Bounding parallel work

[Effective Go](https://go.dev/doc/effective_go#channels) shows why
acquiring a permit inside each new goroutine still allows an unbounded
number of waiting goroutines. [Go's pipeline example](https://go.dev/blog/pipelines)
uses a fixed set of goroutines to process many files. Another approach,
[`errgroup.SetLimit`](https://pkg.go.dev/golang.org/x/sync/errgroup#Group.SetLimit),
makes `Go` wait for capacity before starting a new goroutine. The
caller chooses that limit. An unconfigured group permits unlimited
work. Go's [`GOMAXPROCS`](https://pkg.go.dev/runtime#GOMAXPROCS)
governs simultaneous execution of Go code, so it cannot bound the
number of parked goroutines.

**Finch decision.** [Bound admission](flows.md#choosing-a-parallelism-limit)
even when a caller omits `limit:`. The default of 1,024 is Finch's
starting point for measurement. Try reusable workers first. Count
parked work as well as work running on a CPU. A mapping closure's
returned `.err` occupies an ordinary result position and the remaining
work continues.

### When a child fails

Suppose a child fails while the parent waits for unrelated input.

| System | What happens to the wait? |
| --- | --- |
| [Python `TaskGroup`](https://docs.python.org/3.14/library/asyncio-task.html#task-groups) | An ordinary child exception interrupts the active parent's `await`. The group waits for its children and reports the failures together. |
| [Kotlin `coroutineScope`](https://kotlinlang.org/api/kotlinx.coroutines/kotlinx-coroutines-core/kotlinx.coroutines/coroutine-scope.html) | The failing child cancels the scope body and its siblings. A cancellable wait stops. The caller receives the failure and can handle it. |
| [Swift `async let`](https://github.com/swiftlang/swift-evolution/blob/main/proposals/0317-async-let.md) | The child error surfaces at an explicit throwing await. Leaving the binding unread can discard the error entirely. |
| [Go `errgroup.WithContext`](https://pkg.go.dev/golang.org/x/sync/errgroup#WithContext) | A child error cancels the derived context. An unrelated network read needs [a way to respond](https://pkg.go.dev/context#example-AfterFunc-Connection), such as setting a read deadline. |

```finch
par let header = readHeader()?
par let body = readBody()?
return .ok(assemble(header, body))
```

**Finch decision.** Park `readHeader`, then fail `readBody`. The `?`
on the second declaration triggers [immediate cancellation](parallel.md)
even while the parent waits for `header`. It also interrupts a
[separate read](parallel.md#what-if-the-parent-is-waiting-elsewhere)
in the parent. Cleanup can still take time.
Remove that `?` and handle `body` as a `Result`. The same failure now
leaves the header read running. A compiler that simply joins in source
order could hang on the first version.

### Acquisition can win before the caller resumes

A waiter has just been assigned the last permit. The scheduler has yet
to run it when cancellation arrives. Two questions matter. Who owns the
permit now? Will the caller see a successful acquisition?

| System | Outcome of this race |
| --- | --- |
| [Go `x/sync/semaphore.Weighted`](https://github.com/golang/sync/blob/master/semaphore/semaphore.go) | The gate accounts for the grant before waking the waiter. The waiting path checks cancellation even if readiness won the `select`. If cancelled, it restores capacity and returns the context error. |
| [Kotlin `Semaphore.acquire`](https://kotlinlang.org/api/kotlinx.coroutines/kotlinx-coroutines-core/kotlinx.coroutines.sync/-semaphore/acquire.html) and [`Mutex.lock`](https://kotlinlang.org/api/kotlinx.coroutines/kotlinx-coroutines-core/kotlinx.coroutines.sync/-mutex/lock.html) | Cancellation during suspension can still win after a grant. The primitive releases the resource before throwing. Neither operation checks for cancellation on its unsuspended fast path. |
| [Python 3.14 `asyncio.Semaphore`](https://github.com/python/cpython/blob/3.14/Lib/asyncio/locks.py#L360-L412) | The semaphore subtracts capacity before signalling the waiter. If cancellation interrupts the waiter after that signal, it restores the count and tries to wake the next waiter. |
| [Tokio semaphore](https://docs.rs/tokio/latest/src/tokio/sync/batch_semaphore.rs.html#758-781) | If the pending acquisition future is dropped, its destructor returns permits already assigned to it, including a partial grant for a multi-permit request. |
| [.NET 9 `SemaphoreSlim.WaitAsync`](https://github.com/dotnet/runtime/blob/v9.0.0/src/libraries/System.Private.CoreLib/src/System/Threading/SemaphoreSlim.cs#L641-L675) | Cancellation can remove a queued waiter. If the releaser already removed it for completion, the wait accepts that result. Acquisition can succeed and leave the caller responsible for release. |

A wake alone need not grant anything. In [Python's `asyncio.Lock`](https://github.com/python/cpython/blob/3.14/Lib/asyncio/locks.py#L86-L144)
the releasing task clears the lock and signals the first waiter.
The waiter claims the lock on resumption. If cancelled before claiming
it, the waiter can pass the wake to the next task without unlocking.

**Finch decision.** [Assignment commits the grant](scoped.md#cancelled-after-a-grant-but-before-resuming).
Cancellation observed before body entry skips the user closure. A
committed grant still goes through the waiter's armed cleanup.
Unlike a dropped future, a suspended Finch task needs to run again
to discharge that obligation. Measure the next waiter's delay as well
as checking that capacity returns exactly once.

Kotlin's [cancellable suspension API](https://kotlinlang.org/api/kotlinx.coroutines/kotlinx-coroutines-core/kotlinx.coroutines/suspend-cancellable-coroutine.html)
also illustrates the risk when the return value itself owns a resource.
For [pool checkout](sync.md#checking-out-a-connection), account for the
reply slot's claim even if the borrower never reaches its first query.

### Checking restricted call paths

[Clang's function effect analysis](https://clang.llvm.org/docs/FunctionEffectAnalysis.html)
can infer nonblocking behavior from visible direct calls. Indirect
calls need explicit guarantees. Violations produce warnings.
[Go's runtime](https://go.dev/src/runtime/HACKING) uses a related
technique for a different restriction. Starting from selected runtime
functions, the compiler checks reachable calls for forbidden write
barriers.

**Finch decision.** Start the [check at `onExit`](scoped.md#checking-exit-actions).
Use exported summaries to follow imports and diagnose the first
unsupported operation with its call path. Require a compile error
when a guarantee is missing. Neither precedent establishes a bound on
the amount of cleanup work.

### Holding locks across suspension

[Tokio's mutex](https://docs.rs/tokio/latest/tokio/sync/struct.Mutex.html)
permits holding a guard across suspension and documents FIFO acquisition.
[Rust's standard mutex guard](https://doc.rust-lang.org/std/sync/struct.MutexGuard.html)
is thread-bound for portability because some native locks require
same-thread unlock.

**Finch consequence.** A [Finch mutex](sync.md#task-owned-mutual-exclusion)
records the owning task. Parking must leave the worker free. Once task
migration is supported, resume the owner on a different worker and
unlock there. An imported native guard requires a separate mobility
check. FIFO ordering is a separate policy choice.

### Choosing one ready operation

| API | What wins when two inputs are ready? | What participates? |
| --- | --- | --- |
| [Go `select`](https://go.dev/ref/spec#Select_statements) | One communication chosen uniformly at random | Channel sends and receives |
| [Kotlin `select`](https://kotlinlang.org/api/kotlinx.coroutines/kotlinx-coroutines-core/kotlinx.coroutines.selects/select.html) | First eligible clause by default, randomized with `selectUnbiased` | Operations exposing selectable clauses |
| [Rust Crossbeam `Select`](https://docs.rs/crossbeam-channel/latest/crossbeam_channel/struct.Select.html) | A successful selection starts an operation the caller must finish | Registered channel operations |
| [Rust Tokio `select!`](https://docs.rs/tokio/latest/tokio/macro.select.html#cancellation-safety) | A matching branch completes and the other futures are dropped | Futures whose progress on cancellation depends on the operation |

Tokio documents `read_exact` as a case where restarting can lose
progress. Finch green threads can execute both destructive reads
before either one reports completion. Even perfect cleanup cannot
undo an arbitrary read.

**Finch decision.** [One scheduler chooses a job](patterns-concurrency.md#waiting-for-one-item)
and tracks delivery. It can rotate between ready queues and register
waiters without racing two reads. Defer reservations across independent
sources.

### Atomic ordering

[Go's memory model](https://go.dev/ref/mem) gives data-race-free
programs sequential consistency and orders atomic operations across
locations. [Rust](https://doc.rust-lang.org/std/sync/atomic/enum.Ordering.html)
and [Swift](https://github.com/swiftlang/swift-evolution/blob/main/proposals/0410-atomics.md)
let callers choose an ordering. [Rust's join](https://doc.rust-lang.org/std/thread/struct.JoinHandle.html#method.join)
also specifies when a completed thread's effects become visible.

**Finch decision.** Use one public ordering as in Go. The
[two-counter example](parallel.md#what-other-tasks-can-observe)
rules out two zero reads on every supported architecture. A child
join also orders its cleanup before the caller continues.

### Atomic counter results

Start an integer counter at 10, add 4 and read it again with no other
writers. All three local tests ended at 14. The immediate return
values differed.

| Operation | Returned by the addition |
| --- | --- |
| [Go `Int64.Add`](https://pkg.go.dev/sync/atomic#Int64.Add) | 14 |
| [Rust `AtomicI64::fetch_add`](https://github.com/rust-lang/rust/blob/master/library/core/src/sync/atomic.rs#L3423-L3453) | 10 |
| [Swift `Atomic.wrappingAdd`](https://github.com/swiftlang/swift-evolution/blob/main/proposals/0410-atomics.md) | `oldValue` 10 and `newValue` 14 |

**Finch decision.** [`add` and `fetchAdd`](state.md#what-should-atomic-addition-return)
each return one integer. For the same starting value and delta,
`add(4)` returns 14 for the new total and `fetchAdd(4)` returns 10
for the starting offset. Finch checks overflow before storing the
sum. Rust's `fetch_add` and Swift's `wrappingAdd` wrap on overflow.

### Cancelling an operation

[Erlang processes](https://www.erlang.org/doc/system/ref_man_processes.html)
can receive exit signals. A monitor reports termination separately
with a `DOWN` message. An [OTP supervisor](https://www.erlang.org/doc/apps/stdlib/supervisor.html)
can request shutdown and escalate to a kill after a configured wait.
Abandoning a [server reply](https://www.erlang.org/doc/apps/stdlib/gen_server.html#receive_response/2)
alone leaves the server free to finish its work.

[Go's `CancelFunc`](https://pkg.go.dev/context#CancelFunc) is safe
to call repeatedly and returns without waiting for completion.
[Trio](https://trio.readthedocs.io/en/stable/reference-core.html#trio.CancelScope)
can deliver a request at the next checkpoint inside a cancellation
scope, even if the request came before entry.
[OCaml Eio](https://ocaml-multicore.github.io/eio/eio/Eio/Cancel/index.html)
lets a fiber run under a nested cancellation context and restores
its previous context on exit.

**Finch direction.** Target [one operation](tasks.md#cancelling-one-operation)
on the current task. Let the boundary drain its children and let
the caller continue after a local cancellation. Forced termination
could strand an assigned permit or skip an armed exit action.

### Sharing a fetch

Go's [`singleflight.DoChan`](https://github.com/golang/sync/blob/master/singleflight/singleflight.go)
returns a result channel for each caller. The group provides no
operation for withdrawing an individual waiter. A caller that quits
listening does not automatically cancel the shared function.

[.NET HybridCache](https://learn.microsoft.com/en-us/aspnet/core/performance/caching/hybrid?view=aspnetcore-10.0)
passes the factory a cancellation token that is cancelled when all
callers waiting on the shared operation have cancelled. Coordination
is local to a cache instance.

**Finch decision.** When [the last waiter leaves](patterns-concurrency.md#when-the-last-waiter-leaves),
request cancellation. A new caller can start a replacement while the
old fetch drains if the service has capacity. Retiring reads count
against that limit until they exit.

### Abandoning a service reply

Erlang's [`gen_server`](https://www.erlang.org/doc/apps/stdlib/gen_server.html#receive_response/2)
distinguishes abandoning a request on timeout from waiting again later.
Process aliases allow a late response to be discarded.

**Finch test.** Cancel a [service call](sync.md#one-reply-slot-per-service-call)
after the owner starts its update. Dispatch another call before the old
reply arrives. The first update may persist. Release its abandoned reply
once and deliver only the second reply to the new caller. Retrying a
payment after a timeout still requires an application-level duplicate
check.

### The pool can deadlock without a mutex

[SQLx](https://docs.rs/sqlx/latest/sqlx/struct.Pool.html) returns a checked-out
connection on drop. Go's [database guide](https://go.dev/doc/database/manage-connections)
warns that a pool limit creates a lock-like dependency.
[Calling the pool inside a transaction](https://go.dev/doc/database/execute-transactions)
can also execute a query outside that transaction.

**Finch test.** Give the pool one connection. Hold it in a transaction
and ask a helper to query through the pool. The helper waits for the
very lease its caller holds. Cancel the wait, then run the same helper
with the transaction as its [`Queryable`](sync.md#one-query-across-three-receivers).
This should succeed without a second checkout. A retained ARC alias can
extend that wait even after a helper returns.

## Values and interfaces

### Exporting an initializer

Swift [synthesizes memberwise initializers](https://github.com/swiftlang/swift-book/blob/main/TSPL.docc/LanguageGuide/Initialization.md#memberwise-initializers-for-structure-types)
for structs. Classes have no such initializer. Even if every field is
public, the generated initializer is [at most internal](https://github.com/swiftlang/swift-book/blob/main/TSPL.docc/LanguageGuide/AccessControl.md#default-memberwise-initializers-for-structure-types).
A library author writes a public initializer for clients.

```swift
public struct Ticket {
    public let title: String
    private var revision: Int = 0
}
```

Apple Swift 6.4.2 accepted `Ticket(title: "Fix login")` in a second
file in the same module. It rejected that call from an importing
module. [SE-0502](https://github.com/swiftlang/swift-evolution/blob/main/proposals/0502-exclude-private-from-memberwise-init.md)
lets the compiler omit the less accessible field because it has a
default. Removing `= 0` makes the generated initializer private.

Placement also matters in Swift. Defining a custom initializer in the
struct body suppresses memberwise synthesis. Defining it in an
[extension](https://github.com/swiftlang/swift-book/blob/main/TSPL.docc/LanguageGuide/Initialization.md#initializer-delegation-for-value-types)
can preserve both. Finch uses the declaration's purpose instead.
An explicit initializer replaces the generated one. A named factory
can call the generated one.

[Rust struct expressions](https://doc.rust-lang.org/reference/expressions/struct-expr.html#functional-update-syntax)
require visibility of every field, including fields supplied by the
base value during an update. Rust 1.95 rejected
`Ticket { title: "Updated", ..old }` outside the defining module
because `revision` was private. A public [associated function](https://doc.rust-lang.org/book/ch05-03-method-syntax.html#associated-functions)
can construct the value inside that module.

**Finch decision.** [Infer public construction and `copy`](construction.md#exporting-a-plain-record)
for a public struct when every private field has a default and there
is no explicit initializer. A required private field keeps the pair
module-private. A validating factory needs an [explicit initializer](construction.md#protecting-a-validated-value)
to suppress synthesis when all stored fields are public.

### Initializing a private constant

Swift separates [who can access a property](https://github.com/swiftlang/swift-book/blob/main/TSPL.docc/LanguageGuide/AccessControl.md#access-levels)
from [when it can be initialized](https://github.com/swiftlang/swift-book/blob/main/TSPL.docc/LanguageGuide/Initialization.md#assigning-constant-properties-during-initialization).
The initializer can derive a private constant from public inputs.

```swift
public struct SearchTerm {
    public let text: String
    private let folded: String

    public init(_ text: String) {
        self.text = text
        self.folded = text.lowercased()
    }

    public func matches(_ input: String) -> Bool {
        input.lowercased() == folded
    }
}
```

Apple Swift 6.4.2 printed `true` for
`print(SearchTerm("Finch").matches("FINCH"))`. The caller supplies
only the text. In separate tests the compiler rejected an initializer
that left a constant unset on one path and an assignment to a constant
already initialized at its declaration. A default on an initializer
parameter lets the caller override the fallback before the one
assignment.

**Finch consequence.** A [private `let`](construction.md#setting-a-private-let-once)
needs no builder. For a stored value derived from another field,
keep the explicit initializer in control of updates. Replacing
`text` while preserving `folded` would leave the two inconsistent.

### Copying a validated value

Swift [copies a struct on assignment](https://github.com/swiftlang/swift-book/blob/main/TSPL.docc/LanguageGuide/ClassesAndStructures.md#structures-and-enumerations-are-value-types).
A writable copy can change a `var` field. A `let` field stays fixed.
Swift provides no generated `copy(title:)` operation.

Kotlin [data class copies](https://kotlinlang.org/docs/data-classes.html#copying)
call the primary constructor. This reruns validation. A private
property in that constructor can still be a public `copy` parameter.

```kotlin
data class Ticket(val title: String, private val revision: Int) {
    init { require(revision >= 0) }
}

val ticket = Ticket("Fix login", 0)
val edited = ticket.copy(revision = 42)
```

Kotlin/JVM 2.4.21 accepted the change to 42. Passing −1 failed the
check. Making the **constructor** private is a separate decision.
With a private constructor and public factory the compiler warned
about a public `copy`. Enabling [consistent copy visibility](https://kotlinlang.org/api/core/kotlin-stdlib/kotlin/-consistent-copy-visibility/)
made that call an error.

[C# record updates](https://learn.microsoft.com/en-us/dotnet/csharp/language-reference/builtin-types/record#nondestructive-mutation)
copy first and then apply the changes in a `with` expression.
A cached value derived from the old fields can become stale.

**Finch test.** Suppose changing a title must increment the private
revision. Copying all storage preserves an obsolete revision.
Calling `Ticket(title:)` again resets it to zero. A named update
method can enforce the increment. This is why the [initial design](construction.md#private-fields-and-explicit-initializers)
pairs fieldwise `copy` with generated memberwise construction.

**Finch decision.** Keep [`copy` visibility](construction.md#synthesized-copy)
tied to construction. An importer with a valid `Port` must fail to
compile `port.copy(value: 0)` when construction is private. Also check
a struct holding an array and a file. Replacing an array element in
one copy preserves the other array. Reading either file advances the
same position.

### Which errors propagate?

[Rust's `?`](https://doc.rust-lang.org/reference/expressions/operator-expr.html#the-try-propagation-expression)
can convert a `Result` error using `From`. It can also propagate absence
in an `Option` context.

**Finch decision.** A [postfix `?`](errors.md#lowering-propagation)
propagates the exact error type. Keep conversion visible with `mapError`
and keep absence separate. For `Result<User?, DbError>`, a missing user
is a successful lookup. A test should observe the `guard` branch on
absence and skip it entirely on database failure.

### Inferring a factory error

**Local comparison.** Give a generic function a factory returning
`Result<Cache, E>` and a reply carrying `StartupError<E>`. Use a
factory that constructs only a success. Swift 6.4.2 accepted an
expected reply with `StartupError<Never>`. Rust 1.95 accepted the
equivalent with `StartupError<Infallible>`.

| Context | Swift | Rust |
| --- | --- | --- |
| Return the call from a function with the full result type | Accepted | Accepted |
| Assign to a local with the full result type | Accepted | Accepted |
| Bind the call to an otherwise unused local without a type | Could not infer `E` | E0282 |

The [Swift reference](https://github.com/swiftlang/swift-book/blob/main/TSPL.docc/ReferenceManual/Types.md#type-inference)
describes how an expected type constrains an expression.
[Rust's E0282 diagnostic](https://doc.rust-lang.org/error_codes/E0282.html)
asks for enough information to identify a unique type. In a separate
Rust test, propagating the call with `?` inside a function returning
`Result<(), StartupError<Infallible>>` also worked.

**Finch decision.** Use the error type required at `?` when checking
[inline factories](state.md#when-does-startup-need-an-annotation).
Require an annotation when the error type remains unknown.

### How far to infer associated types

[Rust's iterator example](https://doc.rust-lang.org/book/ch20-02-advanced-traits.html)
chooses `type Item = u32` explicitly in the implementation. Swift's
[rejected SE-0108 proposal](https://github.com/swiftlang/swift-evolution/blob/main/proposals/0108-remove-assoctype-inference.md)
records compiler complexity from inferring associated types across
requirements. Swift retained inference.

**Finch decision.** Infer `Scores.Iter` from `cursor(in:)` and
`ScoreCursor.Item` from `next()`. Diagnose disagreement at the
implementation. The [compiler experiment](plan.md#associated-type-checking-cost)
varies callers independently from conformances. Adding callers should
reuse the binding. No call site should decide it.

### Who can add a conformance?

[Rust's coherence rules](https://doc.rust-lang.org/reference/items/implementations.html#trait-implementation-coherence)
check both overlapping implementations and whether a crate owns a
relevant trait or type. Generic implementations require additional
rules about type parameters.

**Finch decision.** Start with [concrete implementations](traits.md#a-small-coherence-rule).
Use a local one-field struct for a foreign trait on a foreign type.
Compile two libraries with different local wrappers around the same ID.
Both should work together, with each wrapper exposing only the methods
its author forwarded.

### Serialization without public reflection

Serde uses [derive macros](https://serde.rs/derive.html) to generate
implementations. Its [data model](https://serde.rs/data-model.html)
separates a type's description of a value from a format's representation.

**Local comparison.** With Apple Swift 6.4.2, a synthesized
`Encodable` implementation on a struct with `userID` and a private
`token` produced `{"token":"example","userID":7}`. Supplying
[`CodingKeys`](https://github.com/swiftlang/swift-evolution/blob/main/proposals/0166-swift-archival-serialization.md)
with only `case userID = "user_id"` produced `{"user_id":7}`.
Go 1.27.3 produced the second output with an exported `UserID`,
a [JSON tag](https://pkg.go.dev/encoding/json#Marshal) and an unexported
`token`. Applying Go's visibility rule to the Finch `Point` example
would omit both coordinates.

Serde supports [renaming and skipping individual fields](https://serde.rs/field-attrs.html).
Its [`try_from` option](https://serde.rs/container-attrs.html#try_from)
can first decode an intermediate type and then validate a conversion.
Finch can express the conversion as an ordinary fallible call to
[`Port.parse`](reflection.md#validating-decoded-values).

**Finch decision.** Choose [synthesis or an ordinary `impl`](reflection.md#what-a-type-author-controls)
per trait. Derive over all stored fields. A handwritten `Encode` can
rename or omit a field without changing `Debug`. For example, the
user's encoder writes only the ID and the token's own debug method
redacts its value. Separate response types handle different endpoints.

### Missing and null fields

**Local comparison.** With Apple Swift 6.4.2 and synthesized
`Decodable`, `JSONDecoder` rejected `{}` for a record containing
`var retries: Int = 3`. Given `{"retries":2}`, the same record's
`var name: String? = "guest"` became `nil`. An explicit `"name":null`
also yielded `nil`. Swift warned about `let version: Int = 1` and
kept 1 even when the input supplied 2.

Kotlin's [default JSON behavior](https://kotlinlang.org/api/kotlinx.serialization/kotlinx-serialization-json/kotlinx.serialization.json/-json-builder/explicit-nulls.html)
requires a nullable property without a default to appear. It also
[rejects unknown keys by default](https://kotlinlang.org/api/kotlinx.serialization/kotlinx-serialization-json/kotlinx.serialization.json/-json-builder/ignore-unknown-keys.html).
[Serde](https://serde.rs/container-attrs.html#deny_unknown_fields)
ignores extra JSON fields unless the type opts into strict checking.
[RFC 8259 section 4](https://www.rfc-editor.org/rfc/rfc8259.html#section-4)
describes how parsers disagree on repeated names.

**Finch decision.** Use a [declared default](reflection.md#what-must-appear-in-the-input)
for a missing key. An older document can omit a newly added field
with a default. A present `null` still requires an optional field and
always produces `nil`, even when the default contains a value.

### Decoding and construction

Swift can [synthesize `init(from:)`](https://github.com/swiftlang/swift-evolution/blob/main/proposals/0166-swift-archival-serialization.md)
for a type with decodable properties. In a local Swift 6.4.2 test,
one module exported a `Decodable` struct with a private integer,
a private initializer and a public `Port.parse` that accepted only
1 through 65535. A second module observed `Port.parse(0) == nil`,
then decoded `{"value":0}` with `JSONDecoder` and read back 0 through
a public getter. The synthesized initializer never called the factory.

[Kotlin data classes](https://kotlinlang.org/docs/data-classes.html)
show how an immutable property can have a configurable default.
With Kotlin 2.4.21 and `data class Settings(val retries: Int = 3)`,
`Settings()` gave 3 and `Settings(retries = 5)` gave 5. Copying the
second value gave 5. Calling `copy(retries = 7)` gave 7 and left
the original at 5. This tests construction and copying only.

**Finch decision.** Give the [generated struct initializer](construction.md#defaults-on-immutable-fields)
a default argument for a defaulted `let`. A caller or decoder can
supply a different initial value. An omitted `copy` argument preserves
the receiver's value. The proposed [eligibility check](reflection.md#which-records-can-request-decoding)
would also restrict decoding to fields callers can supply.

### Detecting a missing key

In a local Swift 6.4.2 test a handwritten `Decodable` initializer
asked a keyed container for both `contains(.name)` and
`decodeIfPresent(String.self, forKey: .name)`. The [Swift design](https://github.com/swiftlang/swift-evolution/blob/main/proposals/0166-swift-archival-serialization.md)
uses the presence check to distinguish two inputs that yield `nil`.

| JSON | `contains` | `decodeIfPresent` |
| --- | --- | --- |
| `{}` | `false` | `nil` |
| `{"name":null}` | `true` | `nil` |
| `{"name":"Rae"}` | `true` | `.some("Rae")` |
| `{"name":7}` | `true` | Type mismatch at `name` |

Rust's [`serde_with::rust::double_option`](https://docs.rs/serde_with/latest/serde_with/rust/double_option/index.html)
uses the outer option for presence and the inner one for nullability.
The [Finch design](decoding.md#one-lookup-for-a-partial-update)
names the outer cases `.missing` and `.present`. The payload fits the
destination field directly when applying an update.

### String equality and character boundaries

[Swift strings](https://github.com/swiftlang/swift-book/blob/main/TSPL.docc/LanguageGuide/StringsAndCharacters.md)
use canonical equivalence for equality, iterate over extended
grapheme clusters and use string indices for positions.
[Rust's checked split](https://doc.rust-lang.org/std/primitive.str.html#method.split_at_checked)
checks a byte offset against UTF-8 scalar boundaries. [Go](https://go.dev/ref/spec#Comparison_operators)
compares strings byte by byte and [permits arbitrary bytes](https://go.dev/blog/strings).
Finch already requires valid UTF-8.

**Local comparison.** Insert the key U+00E9 with value 1, then
U+0065 U+0301 with value 2. Apple Swift 6.4.2 produced one dictionary
entry. Either lookup returned 2. Rust 1.95 produced two `HashMap`
entries with values 1 and 2. Swift still exposed the two distinct
original byte sequences through its UTF-8 views.

| Input | UTF-8 bytes | Unicode scalars | Swift characters |
| --- | ---: | ---: | ---: |
| U+00E9 | 2 | 1 | 1 |
| U+0065 U+0301 | 3 | 2 | 1 |
| `👩🏽‍💻` | 15 | 4 | 1 |
| `🇩🇪` | 8 | 2 | 1 |

The Rust split accepted offsets 4, 8 and 11 inside `👩🏽‍💻`.
Each split yields valid UTF-8 while dividing a single
[extended grapheme cluster](https://www.unicode.org/reports/tr29/).
Swift's prefix of length one on the decomposed spelling retained
all three bytes.

[Unicode normalization](https://www.unicode.org/reports/tr15/#Concatenation)
also matters at joins. A base letter and a combining accent can
each be in NFC separately while their concatenation needs composition.
Normalizing only at decode time cannot guarantee normalized storage.

**Finch decision.** [Exact equality](everyday.md#which-strings-are-equal)
keeps distinct external keys separate. Normalize explicitly with
`normalized(.nfc)` for canonical matching. [Grapheme iteration](everyday.md#what-is-one-character)
keeps a display label intact when taking a prefix. A parser can use
[checked byte ranges](everyday.md#slicing-at-a-byte-offset) when it
needs scalar boundaries instead.

## Memory, scheduling and native code

### Safe sharing and exclusive transfer

[Swift SE-0430](https://github.com/swiftlang/swift-evolution/blob/main/proposals/0430-transferring-parameters-and-results.md)
uses `sending` at boundaries where a value must be disconnected from
other isolation regions. [Rust](https://doc.rust-lang.org/nomicon/send-and-sync.html)
distinguishes moving a value between threads with `Send` from sharing
a reference with `Sync`.

**Finch consequence.** [Finch `Send`](markers.md) permits continued
use of copies across tasks. A Rust `Send` bound alone cannot certify a
Finch shared handle. Test a movable, unsynchronized Rust value. Its
wrapper may permit an exclusive transfer once all aliases are gone.
Reject use through an old captured alias and reject concurrent access.

### Who can run a destructor?

[Swift deinitializers](https://github.com/swiftlang/swift-book/blob/main/TSPL.docc/LanguageGuide/Deinitialization.md)
belong to classes. They run automatically before deallocation and can
still access instance properties. [Rust's `Drop` trait](https://doc.rust-lang.org/std/ops/trait.Drop.html)
allows a custom hook before field destruction. Both languages prevent
a direct call to the hook.

**Finch decision.** Use [a class-only `Drop` implementation](resources.md#user-defined-cleanup)
with automatic invocation on final strong release. Check the hook like
`onExit`. The extra test for Finch is a cyclic owner whose acyclic
resource must survive until the collector can safely run its hook.

### Promoting a graph to atomic counts

Lean's [`lean_mark_mt`](https://github.com/leanprover/lean4/blob/master/src/runtime/object.cpp)
walks reachable objects using a worklist, skips objects already marked
shared and visits references reported by foreign objects. Its
[header operations](https://github.com/leanprover/lean4/blob/master/src/include/lean/lean.h)
distinguish local and multithreaded counts. CPython's
[PEP 703](https://peps.python.org/pep-0703/#biased-reference-counting)
describes a different design with owner-local and shared counts and
one-way transitions between counting states.

**Finch test.** Run the same graph through all-atomic counts and
[local counts with promotion](counts.md#promotion-at-publication).
Give two parents the same child. Keep one parent on the sender and
publish the other. Repeat with a reference visible only through an
opaque wrapper's descriptor. Compare destruction counts and measure
the first publication separately from subsequent publications.

### Regaining uniqueness

[Rust `Arc::get_mut`](https://doc.rust-lang.org/std/sync/struct.Arc.html#method.get_mut)
requires exclusion of other strong and weak pointers. The Rust library
[Triomphe](https://docs.rs/triomphe/latest/triomphe/) omits weak
references. Its [`get_mut` implementation](https://docs.rs/triomphe/latest/src/triomphe/arc.rs.html)
takes exclusive access to the handle and checks for one strong owner
with an acquire load.

**Finch consequence.** The latter is a closer model for private array
storage. [Check on demand](counts.md#check-on-demand) when an owner
wants to mutate. Neither library changes the count to local mode here.
Finch chooses lazy demotion for eligible private buffers.
Verify that the mode switch excludes all concurrent header accesses
and that republication promotes newly inserted children.

### Cycles at a task boundary

[Nim ORC](https://nim-lang.org/blog/2020/12/08/introducing-orc.html)
combines reference counting with trial deletion. Static analysis limits
collector work to potentially cyclic types. Nim also allows acyclicity
annotations. [Swift's weak properties](https://github.com/swiftlang/swift-book/blob/main/TSPL.docc/LanguageGuide/AutomaticReferenceCounting.md)
make a non-owning back edge visible as an optional.

**Finch consequence.** Keep acyclicity internal. A [weak property](weak.md)
contributes no strong edge, yet can recover access to a live object.
Isolation and cycle analysis need different edge sets. Neither precedent
proves Finch's [drain before transfer](handoff.md#lowering-order).
Test a send that never parks and whose last alias release creates a
cycle candidate. Repeat with a park and a retry. Both must run the
required drain after the final relevant release.

### What a stuck native call actually costs

Go separates [goroutines, threads and execution resources](https://go.dev/src/runtime/HACKING).
Its [C bridge](https://go.dev/src/runtime/cgocall.go) enters syscall
state, and its [scheduler](https://go.dev/src/runtime/proc.go) has
distinct paths for reclaiming execution capacity and stealing runnable
work. Tokio's [blocking task documentation](https://docs.rs/tokio/latest/tokio/task/fn.spawn_blocking.html)
explains why aborting a started blocking call cannot force it to stop.

**Finch test.** Block one worker in a native fixture. Require another
worker to run queued work, an expired timer and a ready socket. Cancel
the blocked task's parent. Its arguments must stay live and its scope
must remain pending. Release the fixture and check for one completion
and the original number of [execution permits](workers.md).

### Importing a Rust crate

Mozilla's [UniFFI](https://mozilla.github.io/uniffi-rs/next/tutorial/Rust_scaffolding.html)
generates Rust glue from an interface description or procedural macros.
The [generated boundary](https://mozilla.github.io/uniffi-rs/next/glossary.html)
uses a C ABI. This is evidence for generating a bridge from an explicit
interface. Arbitrary public Rust APIs add a separate discovery problem.

**Finch test.** Apply [selected exports and whole-crate exports](interop.md)
to the same crate. Add a generic function the generator cannot expose.
The selected interface should remain unchanged. The whole-crate build
should identify the exact unsupported item and suggest an adapter.

### What the backend can verify

Cranelift's [verifier](https://docs.rs/cranelift-codegen/latest/cranelift_codegen/verifier/index.html)
checks well-formed functions. Its [object module](https://docs.rs/cranelift-object/latest/cranelift_object/struct.ObjectModule.html)
emits native objects.

**Finch test.** Remove a required transfer drain from otherwise valid
[MIR](mir.md). Finch must reject the missing cleanup before lowering.
Separately check that valid code passes the backend verifier and links
with the Rust runtime. A working executable that prints `42` establishes
the native path. The ownership checks need their own evidence.
