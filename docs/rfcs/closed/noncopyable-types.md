# RFC — Noncopyable types in Finch

**Status** — Implemented. The [synchronization guide](../../../guide/src/stdlib/sync.md#owning-and-borrowing-synchronization-storage)
covers owning, borrowing and moving `Mutex<T>` and `Atomic<Int>`.
These are the only two noncopyable storage types. They can live in
classes and actors. Generic containers and value fields require copyable
elements.

The [semantic checks](../../../crates/finch-sema/tests/noncopyable_storage.rs)
cover duplicate owners, escaping borrows, forwarding and child lifetimes.
[Native tests](../../../crates/finchc/tests/ergo_compiler_e2e.rs) exercise one
worker, replacement, cancellation and discarded results. The two struct
programs below are now rejection tests. *Today* refers to the historical
baseline `1a4f209`. *Proposed* describes the implemented rules.

## Summary

Make **`Mutex<T>` and `Atomic<Int>` noncopyable**. Each lock and each
atomic counter has one owner. Several tasks can still use it safely.
Given `let seats = Mutex(1)`, the compiler would reject `let b = seats`.
The caller must choose whether to use the same lock, transfer ownership
or start an independent count.

Keep structs copyable. Reject a stored `Mutex<T>` or `Atomic<Int>` field
in a struct. For an independent seat count, put an `Int` in a struct.
For several desks drawing from the same seats, put a `Mutex<Int>` in a
class and pass the class reference.

| What the programmer wants | Finch spelling |
| --- | --- |
| Read the current count | `let count = seats.read()` |
| Start a different count at that value | `let separate = Mutex(seats.read())` |
| Let a helper use the existing lock | `reserve(seats)` |
| Give the lock to a permanent owner | `Inventory(seats: move seats)` |
| Let several clients use that inventory | `let other = inventory` |

This RFC uses the [actor RFC’s caller-side `move`](actors-and-sharing.md#moving-ownership-at-the-call-site)
and its rules for sharing safe classes. The actor RFC can stand on its
own. This proposal adds no further keyword or signature annotation.
Only the two built-in types lose copyability. User-defined structs stay
copyable.

- [What happens when a struct is copied today](#what-a-struct-copies-today)
- [How to share a lock or give it away](#one-mutex-can-serve-many-callers)
- [Which other types should change](#which-other-types-should-change)
- [Rules for the compiler](#language-rules)
- [Changes to real Finch programs](#standard-library-and-application-changes)

## What a struct copies today

*Today.* A seat counter starts at one. A second desk gets a copy of the
first desk. A third starts with a fresh mutex containing the first desk’s
current count. Now the second desk sells a seat.

```finch,compile_fail
import sync

struct Desk {
    let seats: Mutex<Int>
}

func main() {
    let a = Desk(seats: Mutex(1))
    let b = a
    let c = Desk(seats: Mutex(a.seats.read()))

    let _ = b.seats.update { left in left - 1 }
    print(a.seats.read())   // 0
    print(b.seats.read())   // 0
    print(c.seats.read())   // 1
}
```

The first two desks both read zero. The third reads one. Finch copies
each field according to its type. A [mutex is a handle](../../../crates/finch-rt/src/sync/mutex.rs),
so copying the field gives another way to reach the same lock and count.
Repeating the experiment with [`Atomic<Int>`](../../../guide/src/stdlib/sync.md#atomicint)
shows the same behavior.

```finch,compile_fail
import sync

struct Meter {
    let hits: Atomic<Int>
}

func main() {
    let a = Meter(hits: Atomic(0))
    let b = a
    let c = Meter(hits: Atomic(a.hits.read()))
    let _ = b.hits.add(1)
    print(a.hits.read())    // 1
    print(b.hits.read())    // 1
    print(c.hits.read())    // 0
}
```

In the second program `b` increments its counter. The original `a`
sees the increment too. The count in `c` stays at zero.

**Proposed.** Reject both field declarations. Silently sharing the
count is surprising. Silently copying it could let two desks sell the
same seat. A snapshot could also require waiting for a lock the caller
already holds. Make the choice explicit at construction.

A diagnostic for the first program could read as follows.

```text
struct Desk {
    let seats: Mutex<Int>
               ^^^^^^^^^^
Desk must be copyable. Its seats field owns a mutex.
Use an Int field for independent counts or a class for one shared inventory.
```

## One mutex can serve many callers

An **owner** keeps the lock alive and is responsible for releasing its
storage. A **borrow** lets another piece of code use it temporarily.
Acquiring a lock is a separate operation. Many callers can borrow a
mutex at once. Only one runs its `withLock` body at a time.

*Today and proposed.* The parent creates the lock and keeps it alive
until both children finish. Each child asks for one seat.

```finch
import sync

func reserve(_ seats: Mutex<Int>) -> Bool {
    seats.withLock { left in
        if left == 0 { return (left, false) }
        return (left - 1, true)
    }
}

func main() {
    let seats = Mutex(1)
    par let a = reserve(seats)
    par let b = reserve(seats)
    precondition(a != b)
    print(seats.read())   // 0
}
```

`withLock` stores the first value in the pair and gives the second back
to the caller. The winner stores zero and returns `true`. The other
child sees zero and returns `false`. The final read prints zero.

At `1a4f209` Finch passed copied handles. Both calls now borrow
`seats`. The comparison waits for both children, so the parent can then
move the mutex. The helper signature stays the same.

**Reject** `let spare = seats`. A normal assignment would make another
owner. **Reject** moving `seats` while either child can still use it.
Reading it or making another call to `reserve(seats)` remains legal.

### Pass ownership to a class

*Proposed.* A long-lived inventory keeps the mutex. The desks can pass
the inventory around after the function that created it returns.

```finch
import sync

class Inventory {
    let seats: Mutex<Int>
}

func main() {
    let seats = Mutex(1)
    let inventory = Inventory(seats: move seats)
    let other = inventory
    let _ = other.seats.update { left in left - 1 }
    print(inventory.seats.read())     // 0
    // print(seats.read())            // Reject. Inventory now owns it.
}
```

`move seats` transfers the same lock and count. `inventory` and `other`
refer to the same object. The update through `other` is visible through
`inventory`. Uncommenting the last line tries to use the original owner
after transfer.

**Reject** `Inventory(seats: seats)`. The initializer keeps its argument.
`Inventory(seats: Mutex(1))` is fine because the expression creates a
fresh lock. The same rules apply to a class that owns an atomic counter.
An actor can own either type too, although a plain `Int` usually suffices
when only the actor touches it.

### Count across tasks

*Today and proposed.* A counter can be borrowed by several tasks too.

```finch
import sync

func record(_ counter: Atomic<Int>) -> Int {
    counter.add(1)
}

func main() {
    let counter = Atomic(0)
    par let a = record(counter)
    par let b = record(counter)
    precondition(a != b)
    print(counter.read())   // 2
}
```

`add(1)` returns the new count. One child sees 1 and the other sees 2.
The program prints `2`. If a decision depends on several operations,
such as checking a seat count and then reducing it, keep them together
under a lock or inside one [actor turn](actors-and-sharing.md#one-booking-function).
Owning the atomic counter cannot make a sequence of operations indivisible.

## Which other types should change

Start with what a caller gets from `let b = a`. A number can be
copied independently. For a connection, a second reference to the same
endpoint is useful. A grant that must be returned once needs a single
responsible party. Giving two callers the right to return it would be an
error.

### Make the two storage types noncopyable

A `Mutex<T>` holds a protected value. An `Atomic<Int>` is a mutable
integer with indivisible operations. Both fit naturally as fields of
the object whose state they protect. Make the shared identity explicit
at that object. To create an independent value, read the contents and
initialize fresh storage.

This is a language design choice. [Today’s reference semantics](../../../guide/src/stdlib/intro.md)
already keep the handle alive for each user. The change makes it harder
to hide mutable shared state inside an otherwise ordinary value.

### Keep shared handles copyable

| Type | What copying should mean |
| --- | --- |
| [`Semaphore`](../../../guide/src/stdlib/sync.md#semaphore-and-permitattempt) and [`tasks.Pool`](../../../guide/src/stdlib/tasks.md) | Another caller competes for the same quota. No extra permit appears. |
| [`Cancellation`](../../../guide/src/stdlib/tasks.md#cancellation-and-cancellationerrore) | Every client sees the same cancellation signal. |
| [`Service<State>`](../../../guide/src/actors-locks-and-cleanup.md) and proposed actor references | Another client can send a request. The private state remains with the owner. |
| [`Socket` and `Listener`](../../../guide/src/files-and-networking.md) | The references reach the same endpoint. A reader and writer can use one socket concurrently. |
| [`Stream<T>` and `Feeder<T>`](../../../guide/src/stdlib/streams.md) | Share the pipeline or worklist. Use a cursor for a particular traversal. |
| Queues, concurrent maps and [connection pools](../../../stdlib/sql/sql.finch) | All clients see the same queue, entries or capacity. Copy a reference to the object that owns the internal locks. |

`Semaphore` is the closest call. Like a mutex it can make a task wait,
but its public job is to let many clients compete for a shared limit.
Making the gate noncopyable would still leave the question of who may
release a permit. Prefer `withPermit`, which pairs one acquisition with
one release. `PermitAttempt.granted` is a report of success. It carries
no separately owned permit.

*Today and proposed.* While `gate` holds its only permit, `other`
cannot take one. As soon as the block ends, it can. Cancelling through
either name signals the same group.

```finch
import sync
import tasks

func main() {
    let gate = Semaphore(1)
    let other = gate
    gate.withPermit {
        let attempt = other.tryWithPermit { true }
        precondition(attempt.isNone)
    }
    precondition(other.tryWithPermit { true }.isSome)

    let stop = tasks.Cancellation()
    let copy = stop
    copy.cancel()
    print(stop.isCancelled())    // true
}
```

### Keep existing lifetime rules

| Type | Recommendation and reason |
| --- | --- |
| [`Scope`](../../../guide/src/stdlib/tasks.md#scope-and-withscope) | Keep it confined to its block and task. Even a single reference would be unsafe after the scope ended. |
| [`File` and `Reader`](../../../guide/src/files-and-networking.md#independent-positional-readers) | Keep task-local aliases. Ask for a new reader for an independent position. |
| [`Cursor`](cursors.md) | Keep references copyable on one task. The separate cursor RFC covers shared positions and cleanup. |
| [`Hasher`](../../../guide/src/stdlib/prelude.md#hasher) | Keep task-local for now. `hash(into:)` intentionally updates one accumulator. If users need to fork a partial calculation, define an explicit snapshot operation first. |
| [`TempFile` and `TempDir`](../../../stdlib/tempfile/tempfile.finch), [`process.Child`](../../../stdlib/process/process.finch) | Keep one class instance. All aliases see the same cleanup state. Use `scoped` for prompt cleanup and [`Drop`](../../../guide/src/structs-and-classes.md#deterministic-final-cleanup-with-drop) for eligible final releases. |
| [`SecretBytes`](../../../stdlib/mem/mem.finch) and byte buffers | A class reference aliases the same object. `expose()` can separately return an array. Preventing a reference copy would leave that operation unchanged. Keep ordinary arrays as values. |

### When a single-use right would help

A **permit**, the **right to return a checkout**, or the **right to finish
a transaction** would be good candidates if Finch ever let a caller take
one away and complete it later. A similar case is a future foreign handle
that must be destroyed once. Defer those changes until a real API needs
them. A future design would have to carry such a right through a fallible
result and define who releases it if the caller abandons the result.

Today [`sql.poolWithConnection`](../../../stdlib/sql/sql.finch) lends a
connection to a callback and chooses whether to reuse or discard it.
[`withTransaction`](../../../stdlib/sql/sql.finch) coordinates the transaction.
Keep that responsibility with the library. Preventing a copy of the pool
would still let a callback retain a connection beyond its checkout.
That needs a separate check on what may escape the callback.

A single owner can still forget to release a resource. Keep structured
cleanup for cancellation and early returns. Prefer a scoped operation
when the work fits in one call.

### Other languages

[Swift’s `Mutex`](https://github.com/swiftlang/swift-evolution/blob/main/proposals/0433-mutex.md)
and [`Atomic`](https://github.com/swiftlang/swift-evolution/blob/main/proposals/0410-atomics.md)
are noncopyable. Swift also allows a [`~Copyable` struct](https://github.com/swiftlang/swift-evolution/blob/main/proposals/0390-noncopyable-structs-and-enums.md)
to contain them. Assigning such a struct to a new owner consumes the
original binding. Finch would keep all structs copyable and diagnose
the offending field instead. This avoids a second set of rules for
generic functions that take arbitrary structs.

Apple’s [`OSAllocatedUnfairLock`](https://developer.apple.com/documentation/os/osallocatedunfairlock)
shows the other useful convention. A copied handle still refers to the
same lock, as Finch’s mutex does today. In Finch the proposed way to
express that intent is a class reference.

## Language rules

### Separate ownership from safe access

Finch needs three separate answers.

- **Can I copy it?** Keeping both `a` and `b` after `let b = a` requires
  a copyable value. A fresh constructor can initialize either kind.
- **Can another task use it?** The [`Send` check](../../../guide/src/isolation-and-sending.md)
  governs concurrent use.
- **How long may it use it?** Every borrow must end before ownership
  moves or storage is released.

| Example | May copy the binding? | May two tasks use it? |
| --- | --- | --- |
| `Int` | Yes | Yes, each can have a value. |
| `Mutex<Int>` or `Atomic<Int>` | No | Yes, while the owner keeps it alive. |
| A class with a plain mutable `var remaining: Int` | Yes, as a reference | No. One owner can answer requests about it. |
| The proposed `Inventory` with a fixed lock field | Yes, as a reference | Yes, once the compiler proves the class safe to share. |
| A file reader | Yes, as a reference. | No. Only its task can use it. |

### Where storage can live

- **Local or parameter.** A fresh constructor or an owned result
  initializes a binding. A parameter normally borrows for the call.
  A parameter that keeps or transfers the value requires ownership.
  A local `var` can receive fresh storage once its previous borrows end.
  Replacing the value releases the previous storage exactly once.
- **Class or actor.** Store a mutex or atomic in a `let` field. Initialize
  it once, including through a generated initializer. Borrow it through
  the owning reference. Reject replacement, extraction by value and
  `move self.seats`. The owner must outlive every use.
- **Struct, enum, tuple or collection.** Reject direct storage, including
  optional payloads and nested types such as `[Mutex<Int>]`. A type
  alias for a lock is legal and has exactly the same restrictions.
  Storing a reference to the owner preserves the usual `copy` operation.
- **Module.** Preserve the [module state rules](../../../guide/src/actors-locks-and-cleanup.md#module-level-state-rules).
  A module-level `let hits = Atomic(0)` lives for the process. Borrow it
  in place. Reject moving it out. A module-level mutex stays forbidden.

A generic function can still take `Mutex<T>` where `T: Send` is the
copyable protected value. `read()` returns a snapshot of `T`. Ordinary
generic parameters assume copyability, including when bounded by `Send`.
A function that takes an arbitrary `T` and duplicates it cannot be called
with `T = Mutex<Int>`. This also rules out `Result<Mutex<Int>, E>`.
A fallible factory can return `Result<Inventory, E>` instead.

### Calls and returns

| Source operation | Compiler rule |
| --- | --- |
| `reserve(seats)` or `counter.read()` | Borrow for the call. Allow passing the borrow down a chain of ordinary helpers. |
| `sync.withLocks(a, b)` | Borrow both for the operation. Preserve the requirement for distinct locks and the runtime’s stable acquisition order. |
| `let b = seats` or `let b = inventory.seats` | Reject the copy, even at the last use. No transfer is inferred from the absence of later reads. |
| `Inventory(seats: move seats)` | Give up the whole local at argument evaluation. Preserve the same lock, contents and wait state. Reject further uses of the name. |
| `return Mutex(1)` or `return seats` from a function owning the local | Deliver one owned result. The receiving binding becomes the owner. No return annotation is needed. |
| Return a raw lock or counter borrowed from a caller or held in a field | Reject. A caller can receive a snapshot or an owner reference. |
| Pass a raw lock or counter into an external actor request | The request takes ownership. Pass new storage or `move` a whole local. To keep sharing it, [pass its owner](../../../guide/src/stdlib/sync.md#sending-a-request-that-uses-a-counter). Calls on `self` within the same turn can borrow. |
| Capture a lock or counter in an escaping closure, or send it as a service or actor reply | Reject. Those uses can retain or copy it. Pass a shareable owner reference or a snapshot. |

`move` stays in call arguments. Reject `let b = move seats`. For a new
name, bind an owned result. For a new owner, hand the value to its
constructor. Even a voluntary `reserve(move seats)` gives up the name.
Afterward Finch releases the storage if the callee did not pass it on.

**Forwarding example.** The body determines whether a helper must
receive ownership. The distinction is visible at the call that hands
over the lock. Keep the written parameter type plain.

```finch
import sync

class Inventory {
    let seats: Mutex<Int>
}

func inspect(_ seats: Mutex<Int>) -> Int {
    seats.read()
}

func keep(_ seats: Mutex<Int>) -> Inventory {
    Inventory(seats: move seats)
}

func main() {
    let seats = Mutex(1)
    print(inspect(seats))               // 1
    let stock = keep(move seats)
    print(inspect(stock.seats))         // 1
}
```

**Reject** `keep(seats)`. Point to `move seats` inside `keep` when
explaining why the caller must give up ownership. A callback of type
`(Mutex<Int>) -> Inventory` promises to accept a borrow. Reject assigning
`keep` to it. Apply the same rule to trait methods. See the
[actor proposal’s rules for forwarding helpers](actors-and-sharing.md#when-the-helper-needs-ownership).

### Suspension and cancellation

A borrow can span a wait. An ordinary call keeps its owner alive until
the call returns. A `par let` borrow lasts until the child is known to
have finished. For `scope.spawn` the enclosing scope must drain before
the owner can leave. A borrow passed through a closure is valid only
when the compiler proves it cannot escape. A callback saved for later
or queued through `Service.call` can capture a shareable owner reference.
A direct call inside an actor’s current turn can borrow normally. An
outside request must carry the owner reference or explicitly transfer
ownership of a whole local.

```finch
import sync

class Totals {
    let count: Atomic<Int>
}

func countOne(_ count: Atomic<Int>) -> Int {
    count.add(1)
}

func main() {
    let count = Atomic(0)
    par let first = countOne(count)
    // let early = Totals(count: move count)    // Reject. The child can still use count.
    print(first)                               // 1
    let totals = Totals(count: move count)
    print(totals.count.read())                 // 1
}
```

Reading `first` joins the child. A timer or a guess about scheduling
cannot substitute for the join. Moving a class while a child borrows
one of its fields has the same restriction.

### Cleanup on cancellation

The runtime has three responsibilities.

- **Borrow.** Wait for the borrower to finish cleanup before releasing
  the owner. A cancelled waiter must leave the wait queue.
- **Lock grant.** A grant already assigned to a task follows
  [existing cleanup rules](../../../guide/src/stdlib/sync.md#mutext). Release
  it once even when the task never enters the body.
- **Ownership.** After a move, cancellation or failure releases the
  value at its current owner. If a child returns a fresh lock, the result
  slot owns it until delivery or discard. Never restore the sender’s
  old binding.

A borrowed counter remains usable from `onExit` if the owner outlives
that action. The action still cannot acquire a mutex. Copy restrictions
never relax Finch’s cleanup checks.

## Standard library and application changes

At `1a4f209`, **36 structs** in [`stdlib/`](../../../stdlib) store at least one of the two
types. This count includes test helpers in those sources. It counts
declared fields, including arrays of locks. It excludes locals, parameters,
module constants and fields reached only through another type.

| Field type | Fields | Containing structs |
| --- | ---: | ---: |
| `Mutex<T>`, including three arrays of mutexes | 35 | 28 |
| `Atomic<Int>` | 38 | 20 |
| Both categories combined | 73 | 36 distinct structs, with 12 in both rows |

The eight structs affected only by the atomic rule include `Logger`,
`Tracer` and `OnceFlag`. The right change depends on what the surrounding
type represents.

### Keep configuration as a value

[`Logger`](../../../stdlib/log/log.finch) uses `copy(target:)` and
`copy(minLevel:)` to create different settings. Those copies intentionally
share sequence numbers and the count of active operations. Move both
atomics into a private class. Here is a runnable example with one counter.

```finch
import sync

class Counts {
    let sequence: Atomic<Int>
}

struct Logger {
    let target: String
    let counts: Counts
}

impl Logger {
    func nextId() -> Int {
        self.counts.sequence.add(1)
    }
}

func main() {
    let counts = Counts(sequence: Atomic(0))
    let web = Logger(target: "web", counts: counts)
    let db = web.copy(target: "db")
    print(web.target)    // web
    print(db.target)     // db
    print(web.nextId())  // 1
    print(db.nextId())   // 2
}
```

Both targets keep their own names. Both loggers allocate IDs from
`counts`. In the real `withLoggedOperation` method, keep a reference
to the counts object across `scoped` and call `counts.activeOps.add(-1)`
in `onExit`. The current `let activeCounter = self.activeOps` would
copy a raw atomic.

### Give a shared object one identity

Use a class for [`TokenBucket`, `OnceFlag` and `BoundedQueue`](../../../stdlib/sync/sync.finch).
Callers should agree on the number of tokens, the first claim and the
contents of the queue. A [`SqlPool`](../../../stdlib/sql/sql.finch) likewise
needs one set of idle connections and counts. A public struct can still
hold a private owner reference when its other fields have value semantics.

For the [web archiver](actors-and-sharing.md#one-context-for-the-run),
`class CrawlContext` holds `let activeFetches: Atomic<Int>` and
`let peakInFlight: Mutex<Int>` directly. Its workers can still overlap
their HTTP calls. The `Frontier` actor handles the separate decision
about which URLs to admit.

### Keep separate locks for separate parts of a map

[`ConcurrentMap` and `ConcurrentSet`](../../../stdlib/sync/sync.finch) divide
their contents into 32 parts called *shards*. Today each stores an array
of locks. Give each shard a class that owns one lock. The array then
contains ordinary references. [`Combinable`](../../../stdlib/tasks/tasks.finch)
can use the same pattern for its 32 independent slots.

This two-shard example runs today on one task.

```finch
import sync

class MapShard<K: Hashable & Send, V: Send> {
    let entries: Mutex<[K: V]>
}

struct ConcurrentMap<K: Hashable & Send, V: Send> {
    let shards: [MapShard<K, V>]
}

func main() {
    let empty: [Int: Int] = [:]
    let first = MapShard(entries: Mutex(empty))
    let second = MapShard(entries: Mutex(empty))
    let pair = [first, second]
    let map = ConcurrentMap(shards: pair)
    let copy = map
    let _ = copy.shards[0].entries.update { old in
        var next = old
        next[2] = 42
        return next
    }
    precondition(map.shards[0].entries.read()[2] == .some(42))
    precondition(map.shards[1].entries.read().isEmpty)
}
```

The first check shows that both maps refer to the same first shard.
The second shows that the shards are independent. Construct each one
separately. Filling the array with 32 copies of one reference would
make all keys compete for the same lock.

### Keep both ends of a pipe connected

[`MemoryDuplexTransport.pair()`](../../../stdlib/io/transport.finch) stores
the same mutex in A’s outbox and B’s inbox. It does the same thing in
reverse and shares two atomic flags. Just changing the endpoints from
structs to classes would still try to give each mutex two owners.

Instead, create one object per direction. Each owns a byte queue and
the flag saying its writer has closed. Both ends refer to that object.
Each endpoint keeps its own pending bytes and count of bytes sent.

```finch
import sync

class Direction {
    let bytes: Mutex<[UInt8]>
    let closed: Atomic<Int>
}

class Endpoint {
    let inbox: Direction
    let outbox: Direction
    let pending: Mutex<[UInt8]>
    let bytesSent: Atomic<Int>
}

func pair() -> (Endpoint, Endpoint) {
    let empty: [UInt8] = []
    let ab = Direction(bytes: Mutex(empty), closed: Atomic(0))
    let ba = Direction(bytes: Mutex(empty), closed: Atomic(0))
    let a = Endpoint(
        inbox: ba, outbox: ab, pending: Mutex(empty), bytesSent: Atomic(0)
    )
    let b = Endpoint(
        inbox: ab, outbox: ba, pending: Mutex(empty), bytesSent: Atomic(0)
    )
    return (a, b)
}

func main() {
    let (a, b) = pair()
    let _ = a.outbox.bytes.update { q in q.appending(UInt8(7)) }
    let _ = a.bytesSent.add(1)
    print(b.inbox.bytes.read().count)    // 1
    print(a.inbox.bytes.read().count)    // 0
    let _ = a.outbox.closed.add(1)
    print(b.inbox.closed.read())         // 1
}
```

A’s write reaches B, the reverse queue stays empty and B sees A close
its side. Keep the existing transport’s read loops, error handling and
behavior for pending bytes.

All three runnable migrations work within one task today. Sharing their
class references across tasks also requires the [class sharing rules](actors-and-sharing.md#what-may-cross-a-task-boundary)
from the actor RFC.

## Compiler and runtime work

1. **Record copyability separately from `Send`.** Mark the two built-in
   [type identities](../../../crates/finch-sema/src/ids.rs). Follow aliases and
   substitutions. In [declaration checking](../../../crates/finch-sema/src/collect.rs)
   reject invalid fields before generating initializers or `copy`.
   Stop at a class or actor reference. Still check that object’s own
   declaration and whether it is safe to share.
2. **Check uses and lifetimes.** Extend [ownership checking](../../../crates/finch-sema/src/isolation.rs)
   and [capture analysis](../../../crates/finch-sema/src/closures.rs) to track
   owners, live borrows and moves across branches, loops, task joins and
   cleanup. Record which parameters a function consumes or retains.
   Export that information for other modules. Reject indirect calls,
   type erasure or foreign calls that could conceal an escaping borrow.
3. **Make cleanup explicit.** In [MIR](../../../crates/finch-mir/src), Finch’s
   intermediate code, represent a borrow separately from creating another
   owner. A transfer passes responsibility for cleanup exactly once.
   Check this before [optimizing reference counts](../../../crates/finch-mir/src/passes/arc_elaborate.rs).
   A last-use optimization cannot make an illegal source copy valid.
4. **Preserve the underlying storage.** Keep a stable address for the
   [lock](../../../crates/finch-rt/src/sync/mutex.rs) and [counter](../../../crates/finch-rt/src/sync/atomic.rs).
   The runtime can keep internal references while a worker parks. Moving
   the owner transfers the existing storage. It never reads the protected
   value, acquires the lock or changes the arithmetic of `add` and `fetchAdd`.
5. **Ship the library and checks together.** First support shareable
   owner classes. Convert the affected library types and examples,
   then enable the copy diagnostics. Update the guide, editor hints and
   documentation tests. The two “today” copy programs become expected
   rejections. Keep the working borrow and migration examples.

## Checking the proposal

See the [bounded copyability check](../../kani-regressions.md#language-and-library-regressions)
for the difference between a stored handle and a reference to its owner.

These commands exercise the current compiler from the repository root.

```sh
finch doctest docs/rfcs/closed/noncopyable-types.md --run
finch doctest docs/rfcs/closed/noncopyable-types.md --run --release
```

The two `finch,compile_fail` programs reject storage in copyable
structs. The runnable examples exercise shared borrows, explicit
ownership transfer, cancellation and the library migrations.

The following cases define the acceptance criteria.

| Case | Required outcome |
| --- | --- |
| Put either type in a struct, optional, tuple, type alias used as a field, collection or generic box | Point at the field or use that would copy it. Accept a class reference in the same position. |
| Duplicate a local or extract a field, including through a callback or trait | Reject the copy. Point to the original owner. Offer a snapshot, a borrowed call or a class reference as appropriate. |
| Borrow across two children or a nested helper | Preserve one lock or counter. Reject a move until every relevant child joins. Repeat with a worker limit of one. |
| Give an initializer or forwarding helper ownership | Require `move` for a named input. Accept a fresh expression. Reject a later read, including through another module. |
| Fail after moving an argument, cancel a waiter, cancel after grant, discard a child result | Preserve one owner until the last use. Release each grant and destroy each owned value once. Run cleanup on every path. |
| Exercise a logger, map, duplex transport and crawler concurrently | Preserve one sequence, independent shards, connected endpoints and one peak count. Check both success and cancellation. |
| Borrow a module atomic from `onExit` and try a lock acquisition there | Accept the counter update. Reject the potentially blocking acquisition. |

Extend the [runtime verification suite](../../../scripts/verify-unsafe.sh) for
any changes to lifetime or grant handling. Include cancellation and moves
in the bounded Kani cases and exercise actual storage lifetimes under Miri.
