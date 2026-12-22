# RFC — Ranges and lazy collection operations

**Status** — Implemented. See [Ranges and lazy views](../../../guide/src/stdlib/ranges.md) for integer bounds, lazy operations, early termination and [manual iteration](../../../guide/src/stdlib/streams.md).

## Stop after the second match

Give a friend a stack of numbered cards. Ask them for
the squares of the first two odd numbers. Which card do they leave
on top?

```finch,ignore
import ranges

func main() {
    let cards = [1, 2, 3, 4, 5, 6].iter()
    let squares = cards.view()
        .filter { n in n % 2 == 1 }
        .map { n in n * n }
        .take(2)
    let answer = squares.toArray()
    precondition(answer == [1, 9])
    let next: Int? = cards.next()
    precondition(next == .some(4))
}
```

| Request | Cards read | Value delivered |
| --- | --- | --- |
| Construct the view | None | No value yet |
| First result | 1 | 1 |
| Second result | 2, 3 | 9 |
| Ask whether there is a third result | None | End of this view |
| Read `cards` directly | 4 | 4 |

**The source determines whether you can start over.** A view of an
array opens a new cursor whenever you iterate it. A view of `cards`
continues from the current position. Opening that view a second time
starts a new two-item allowance at the source’s current position.
Continuing the same already exhausted view cursor always returns `nil`.

## Pull adapters and streams

This prints `1`, `9`, `4` in both native profiles.
[PullSource](../../../stdlib/iter/iter.finch) already implements
`Cursor`. The pull adapters preserve exactly the position we want.

```finch
import iter
func main() {
    let input = iter.pullFromArray([1, 2, 3, 4, 5, 6])
    let odds = iter.pullFilter(input) { n in n % 2 == 1 }
    let squares = iter.pullMap(odds) { n in n * n }
    let two = iter.pullTake(squares, count: 2)
    for value in iter.collectSteps(two) { print(value) }
    let next: Int? = input.next()
    print(next ?? 0)
}
```

[Streams](../../../guide/src/stdlib/streams.md) have lazy
`filter` and `map`. This prints `0`, `4`, `16`, `36`.

```finch
import streams
func main() {
    let xs = (0..<8).stream()
        .filter { x in x % 2 == 0 }
        .map { x in x * x }
        .toArray()
    for n in xs { print(n) }
}
```

Choose according to when the work should happen.

| Operation | When does it consume input? |
| --- | --- |
| `items.filter(...).map(...)` | Produces two arrays eagerly. Good when the intermediate result is useful. |
| `iter.pullTake`, `pullMap` and `pullFilter` | A call to `next` drives each stage. |
| `iter.chunked` and `iter.windows` | Build all chunks or windows eagerly. |
| [`iter.streamTake`](../../../stdlib/iter/iter.finch) | Pulls no more than the requested count and stops without a lookahead. |
| [`iter.streamDrop` and `streamChunked`](../../../stdlib/iter/iter.finch) | Skip elements or build one chunk when the caller asks for a result. |
| [`streams.takeStream`](../../../stdlib/streams/streams.finch) | An explicit terminal operation returning an array. |

Keep eager [string and array operations](string-and-array-search.md).
Use `.view()` for a chain whose results should be computed on demand.
Use `.stream()` when a source or stage needs structured tasks. Bring
the same pull semantics to the sequential methods on streams.

## What to borrow

[Range-v3](https://ericniebler.github.io/range-v3/index.html) separates
algorithms, views and actions. Its [view catalogue](https://ericniebler.github.io/range-v3/group__group-views.html)
is a useful checklist for composition. Borrow its small composable
stages. Keep Finch’s method chaining and ordinary immutable return values.
A sorting action becomes `sorted()`. A pipeline ends at an ordinary
loop or terminal method.

[Kotlin sequences](https://kotlinlang.org/docs/sequences.html) offer an
explicit switch from collections to lazy work. [Rust iterators](https://doc.rust-lang.org/std/iter/trait.Iterator.html)
make consumption observable. [Python itertools](https://docs.python.org/3/library/itertools.html)
demonstrates how far a small toolbox goes. [Swift Algorithms](https://github.com/apple/swift-algorithms/blob/main/Guides/Chunked.md)
helps distinguish fixed chunks from consecutive groups. A full
translation of the C++ iterator categories or a collection of operator
overloads would add complexity without helping the card example.

## The first release

### Make numbers useful as ranges

Expose read-only `lowerBound`, `upperBound`, `isEmpty` and `contains(_:)`
on finite `Range<Int>` and `ClosedRange<Int>`. Bounds and membership
take constant time even when the number of values cannot fit in `Int`.
Preserve the
endpoints as written. `a..<b` is empty when `a >= b`. `a...b` is
empty when `a > b`. A closed range can include the largest integer.
Never compute `upperBound + 1` to implement that case.

Use `(2..<10).view().stepBy(3)` for `2, 5, 8` and
`(2..<10).view().reversed().stepBy(3)` for `9, 6, 3`.
For integer sources compare the remaining distance to the stride
before adding, so the final step cannot trap. Expose a checked
`exactCount() -> Int?` where the exact count is known but might
overflow. [Random sampling](random.md) can use the endpoints directly.

### Put the state on a cursor

`view()` on a `Sequence` creates a `View<T>`, also a `Sequence`.
It holds a factory for a task-local cursor. It can capture a source
and ordinary closures. Each cursor has its own counters, window
and exhaustion flag. Hold the original value by normal Finch value
or reference semantics. For example, reassigning the original array
does not mutate the one already captured. Effects inside a captured
class are still observable. No adapter starts a task on construction.

```finch,ignore
import ranges

func firstPair<S: Sequence>(_ source: S) -> [S.Item] {
    source.view().take(2).toArray()
}

func main() {
    let values = [1, 2, 3]
    precondition(firstPair(values) == [1, 2])
    precondition(firstPair(values) == [1, 2])
    let position = values.iter()
    precondition(firstPair(position) == [1, 2])
    precondition(firstPair(position) == [3])
}
```

A generic `S: Iterable` may require a scope. It can still use `for`
and algorithms like `ranges.first(source, where: predicate)`. For
chaining, `ranges.stream(source)` adapts it to `Stream<S.Item>`,
opening `cursor(in:)` inside the consuming scope. A true `Stream`
already has that scope contract. Keep it out of `Sequence` and
never leak a cursor past its scope. The same `take` and `drop`
kernels can serve both kinds of cursor.

### What each stage promises

| Stage | Contract for one output | Extra storage |
| --- | --- | --- |
| `map`, `enumerated(start:)` | One upstream item. Counting starts at zero by default. | Constant |
| `filter`, `compactMap` | Pull until a hit or EOF. No speculative call after a hit. | Constant |
| `take(n)` | Check remaining count before pulling. A nonpositive count never opens the source. | Constant |
| `drop(n)` | On first demand skip up to `max(0, n)` items. | Constant |
| `takeWhile`, `dropWhile` | The first false item is consumed by `takeWhile` and emitted by `dropWhile`. | Constant |
| `stepBy(k)` | Yield item zero first. Skip `k - 1` only on subsequent demand. | Constant |
| `chunked(size: k)` | Up to `k` values. Keep a final short group. | At most `k` items |
| `windows(size: k)` | First `k`, then one new value per window. Full windows only. | Ring of `k` items |
| `chain` | Open the second source on demand after the first is exhausted. | Constant |
| `zip` | Pull left, then right. Stop at the shorter side. | At most one unmatched item |
| `flatMap` | Drain the current inner cursor before asking for a new one. | One inner cursor |

A window is an owned snapshot. Holding the first one cannot change
what it contains when the ring advances. Output copying can cost
`O(k)` per window. A later specialized reduction can avoid that copy.
Define nonpositive sizes and strides to yield empty views without
opening the source, matching the [existing helpers](../../../stdlib/iter/iter.finch).
Apply this uniformly to streams. A filter that never matches on an
infinite source can wait forever. Place `take` **before** it to limit
input work, **after** it to limit matches.

For `zip`, if the right side ends first, a left value has already
been read. Document that cost on single-pass sources. For example,
zipping a cursor over `[1, 2, 3]` and one over `["a"]` to exhaustion
leaves `3` on the left. Early exit after the first pair leaves `2`.
Generic cursors have no rewind operation. Do not silently buffer a
consumed value where another alias cannot see it.

### Where evaluation ends

`first(where:)`, `contains`, `any` and `all` stop at the first decisive
value. `reduce`, `count`, `toArray` and `join` drain the view.
`sorted` drains and returns an array. A reverse view requires a
source that can start at the end. Expose `reversed` directly on
indexable sources and their reversible views. Preserve that capability
through stages that support it, or require `toArray().reversed()`.
No accidental full buffering of a cursor.

**Reject** `stream.iter()`. Explain that an owned producer needs a
traversal scope and suggest `for`. Reject reversal of a forward-only
cursor without explicit collection. Do not turn errors into EOF.
For `Stream<Result<T, E>>` keep `.err` as an element until a fallible
terminal operation handles it. Early return, `break` and cancellation
release local windows and drain scoped children. An externally owned
cursor keeps its remaining position.

## Implementation and acceptance

1. Reuse [`pullTake` and related adapters](../../../stdlib/iter/iter.finch)
   on the cursor path. Open a cursor once. Give range expressions
   direct bound access. Check any inferred associated types before
   lowering. A generic call must never lower to an empty placeholder.
2. Implement the common pull logic once, with thin sequence and
   scoped-stream wrappers. Replace eager staging in the `stream*`
   helpers. Keep `batched(size:flushAfterMs:)` for time-based batching.
   It has a different scheduling contract from `chunked`.
3. Test with a cursor that records every `next`. Cover `take(0)`,
   `take(1)` on an endless source, aliases, early return, nested optionals,
   empty windows, final short groups, both zip orders and a source
   that refuses an extra read. Compare finite results to the current
   eager algorithms. Run the same cases on closure-backed cursors
   and a scoped stream. Validate cleanup with [the proof plan](../../kani-regressions.md).
4. Measure peak storage and the number of pulls on a million inputs
   with `take(5)`. Fuse adjacent stages only if the observable order
   of calls, cancellation and releases is identical. Defer products,
   permutations, multi-pass cycling and arbitrary lookahead until
   their storage and single-pass contracts are explicit.
