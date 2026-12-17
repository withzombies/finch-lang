# Who advances an iterator?

**Decision.** Collections and streams implement `Iterable`. Each
traversal calls `cursor(in:)` once to create a task-local class
instance. Each call to
`next() -> Item?` advances its position. The collection can stay a
struct with immutable methods. A class gives the cursor identity.
The compiler can often represent that identity with local variables.

## One cursor per traversal

```finch
let scores = [10, 20]

for a in scores {
    for b in scores {
        print(a + b)
    }
}
```

This prints 20, 30, 30, 40. The outer loop creates one cursor. Each
entry into the inner loop creates a fresh one. Neither loop changes the
other's position. An array cursor holds a snapshot of the array at loop
entry. Reassigning the original binding cannot change that snapshot.

A [string cursor](everyday.md#what-is-one-character) yields one
`String` per extended grapheme cluster. Advance from the previous
boundary. A loop over `text.utf8` yields bytes and a loop over
`text.scalars` yields Unicode scalar values.

Use [associated types](traits.md#who-chooses-the-item-type) to give
each source one cursor type and each cursor one item type. The two
implementation signatures supply both choices.

```finch
trait Cursor {
    associatedtype Item
    func next() -> Item?
}

trait Iterable {
    associatedtype Iter: Cursor
    func cursor(in scope: Scope) -> Iter
}

struct Scores {
    let values: [Int]
}

class ScoreCursor {
    let values: [Int]
    var index: Int
}

impl Iterable for Scores {
    func cursor(in scope: Scope) -> ScoreCursor {
        ScoreCursor(values: self.values, index: 0)
    }
}

impl Cursor for ScoreCursor {
    func next() -> Int? {
        if self.index >= self.values.count { return nil }
        let value = self.values[self.index]
        self.index += 1
        return .some(value)
    }
}
```

`Scores` ignores the scope because it reads a snapshot. The return type
of `cursor(in:)` fixes `Scores.Iter` to `ScoreCursor`.
Its `next()` fixes `ScoreCursor.Item` to `Int`. Following both steps
gives `Scores.Iter.Item == Int`.

Evaluate the source once. A loop over `Scores` behaves like this code
with private loop locals and cleanup on every exit.

```finch
let source = Scores(values: [10, 20])
withScope { scope in
    let cursor = source.cursor(in: scope)
    while let item = cursor.next() {
        print(item)
    }
}
```

This illustrates the lifetime of the cursor. The loop body keeps its
usual control flow. In particular, `return` and `?` still exit the
enclosing function.

Advance before entering the body. A `continue` requests another item.
A `break` makes no further calls. Once exhausted, a cursor keeps
returning `nil`. For optional elements, `.some(nil)` is an item.
Only the outer `nil` ends the loop.

## Aliases and independent positions

An array can also provide a concrete `cursor()` helper for manual
stepping. It starts no work. Generic code using `Iterable` calls
`cursor(in:)` even when the concrete source happens to be an array.

```finch
let a = scores.cursor()
let b = a
let c = scores.cursor()

let first = a.next()    // .some(10)
let second = b.next()   // .some(20)
let again = c.next()    // .some(10)
```

Assignment preserves [class identity](values.md). Obtain an independent
position from the collection. The loop's hidden cursor is inaccessible
to its body. For manual stepping, use `while let` on a named cursor.
There is no implicit rewind or clone. A cursor is task-local. **Reject**
two children capturing it. In [parallel iteration](flows.md), one task
advances the source and hands workers eligible items under the usual
sharing or exclusive transfer rules.

The same distinction applies to [file readers](resources.md#independent-read-positions).
Two calls to `file.reader()` create independent positions. Assigning a
reader to another binding shares its position.

## Single-pass sources and resource cleanup

**Proposed library rule.** A repeatable collection supplies a snapshot.
Aliases of a single-pass query share a [reference-counted handle](resources.md)
whose state records whether the query is fresh, active, or closed.

```finch
let rows = transaction.rows()
for result in rows {
    let row = result?
    if row.isEndMarker { break }
    consume(row)
}
transaction.commit()?
```

The first loop opens a scoped traversal. A second loop through any
alias yields one `.err(.alreadyStarted)` and ends, even after an early
break. An unsuccessful opening must leave the first traversal alone.
A fresh call to `transaction.rows()` requests another query. A commit
while a traversal is active returns a busy error. Test these library
checks with an alias stored in a struct.

The loop owns its traversal. On exhaustion, `break`, `return`, `?` or
cancellation, stop pending reads and drain any producer. Finish the
traversal before commit. The source records that traversal has ended.
Release the loop's references once. A blocked producer join belongs
to scope cleanup. Final ARC release must remain bounded.

A manually obtained cursor follows ordinary ARC. Returning it or
saving a closure that uses it is legal within its task. A cursor that
still needs a session retains its [connection](sync.md#checking-out-a-connection).
An active manual traversal can delay commit. Never reuse a driver
buffer behind a live row. Return owned data or retain stable storage
for the row's lifetime. Use `Result<Row, DbError>` as the item type so
a read failure remains distinct from exhaustion.

## Where the loop scope comes from

**Decision.** Only `for` can supply a traversal scope implicitly. If
opening a cursor requires a `Scope`, the factory declares that parameter
and ordinary callers pass it explicitly. Being inside a loop or a
`withScope` block never fills in a missing argument.

```finch
func first<S: Iterable>(_ source: S) -> S.Iter.Item? {
    for item in source {
        return .some(item)
    }
    return nil
}
```

The loop owns this traversal. If the source starts producers, the early
return stops and drains them before `first` returns the item. An empty
source yields `nil`. The helper needs no scope parameter because it
finishes its own work. Even inside a longer-lived service scope, each
loop has its own cleanup boundary. A nested loop can exit without
stopping the outer traversal.

## Do streams need another trait?

**Decision.** Use the same `Iterable` and `Cursor` traits for streams.
A socket reader can park in `next()`. An adapter that starts producers
uses the [scope passed to its factory](tasks.md#dynamic-children-and-long-lived-work).
Both use the same `for` loop as an array.

```finch
import streams

let updates = streams.merge(local.events(), remote.events())
for event in updates.buffer(capacity: 8) {
    if isCurrent(event) { break }
    apply(event)
}
```

Creating `updates` does nothing. On the first traversal the buffer
starts a producer that consumes the merge. The merge starts two readers.
If one is parked on input and the producer is waiting for space, `break`
must wake both and drain the whole subtree before the next statement.
Each child opens its input with a fresh nested scope on its own task.
It keeps its cursor local and sends only items across the boundary.
**Reject** a cursor that stores `scope` or a child that captures the
parent's scope. A buffered cursor can hold the receiving end of the
library's internal queue instead.

For manual iteration, the caller chooses the scope explicitly.

```finch
withScope { scope in
    let reader = updates.cursor(in: scope)
    if let event = reader.next() { apply(event) }
}
```

**Reject** `updates.cursor()` even inside this `withScope` block.
The merged source declares only `cursor(in:)`. Suggest the missing
`in:` argument. `reader.next()` takes no scope and may still suspend.

A retained reader cannot extend the lifetime of its producer. On scope
exit, close the receiving end and discard unclaimed items. Reads through
any alias then return `nil`. A plain snapshot cursor has no dependency
on the scope and remains usable within its task under ordinary ARC.

A separate `Stream` trait with `open(in:)` would give `for` two possible
factories when a type implements both traits. A single factory also
lets [zip](merge.md#chain-zip-and-merge) pair a collection and a live feed
without converting either input.

### Which sources can open independent readers?

**Library decision.** [Merge](merge.md#start-with-two-inputs) expects
independent inputs. Document how each source behaves when reopened.
Keep the existing `Iterable` and `Send` bounds.

| Source | Plain traversal | Concurrent merge |
| --- | --- | --- |
| Array of integers | Fresh snapshot cursor | Safe to open a cursor per child |
| Shareable description of a live feed | Fresh subscription | Safe if each open is independent |
| Rows tied to a local transaction | One traversal | Reject the task-local connection |
| Shareable handle to one consuming queue | One shared position | `Send` alone cannot guarantee independent reads |

`Send` describes safe sharing. Two thread-safe handles may still read
from the same queue. A marker on the handle type cannot establish
whether these two particular handles refer to distinct queues.
Document that readers of one consuming queue divide the items.
To observe every item twice, request two subscriptions from a source
that supports them. See the [comparison with Go and Swift](comparisons.md#single-pass-inputs).

Keep eager array `parMap` on collections and lazy `parMap` on pipeline
types while testing. Avoid competing defaults on `Iterable` that would
need the expected return type to select eager or lazy execution.

## Avoiding a heap allocation

Start with an ordinary class as a reference implementation. In optimized
builds, target **zero cursor heap allocations, zero per-step cursor ARC
operations and no unused scope setup** for direct range and array loops.
Count source, element and loop body allocations separately.

| What the compiler can prove | Representation |
| --- | --- |
| The concrete factory and step are visible, and all uses reduce to field accesses | Replace the cursor with local fields. A range needs a current value and bound. An array needs a buffer snapshot, length, and index. |
| The cursor needs an address but stays within a known frame | Consider a bounded stack slot when every use accepts that representation. |
| An ordinary cursor escapes, may form a cycle, or crosses an unknown call | Keep the normal heap object and ARC. |

Two local aliases may use the same set of fields if analysis proves
they name the same cursor. A heap fallback is valid only for programs
that already pass lifetime and isolation checks. It cannot make
cross-task sharing of a local cursor safe. See [MIR placement](mir.md#cursor-placement)
and [native loop lowering](cranelift.md#an-array-cursor-as-a-loop).

## Alternatives and tests

Returning `(Item, Self)?` carries a replacement iterator through each
step. Returning `(Item, Position)?` puts a separate position in the loop
and asks each source to interpret it. The class design gives arrays and
driver cursors one method shape. Scalar replacement can recover the
simple index loop without exposing positions in the public API.

- Check empty, singleton, nested, and optional-element loops. Modify the
  original array binding while iterating. Test aliases and a cursor
  returned from a helper with and without optimization.
- Compare range and array sums to hand-written index loops. Inspect
  allocations and retain counts at lengths 0, 1, and 10,000. Include
  an opaque call that retains a collection cursor to test heap fallback.
- Park inside a loop body, resume, then check the next item. Cancel
  during a parked read and count releases. Exercise early exit with a
  full producer buffer. Check that an exhausted cursor never reads again.
