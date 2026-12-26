# Ranges and lazy views

[API reference](../api/index.md) · [`ranges`](../api/ranges.md)

Import `ranges` to compute a result one element at a time. An ordinary
array `map` or `filter` still creates an array. Start with `view()` when
you want to stop partway through a source or combine several stages.

```finch
import ranges

func main() {
    let cards = [1, 2, 3, 4, 5, 6].iter()
    let squares = cards.view()
        .filter { n in n % 2 == 1 }
        .map { n in n * n }
        .take(2)
    precondition(squares.toArray() == [1, 9])
    precondition(cards.next() == .some(4))
}
```

Creating the view reads nothing. The first request reads card 1. The
second reads 2 and 3. The allowance is now zero, so asking whether
there is another square leaves card 4 untouched.

## Ranges at integer limits

`Range<T>` and `ClosedRange<T>` expose read-only `lowerBound` and
`upperBound` of type `T`. Ranges of integers also have `isEmpty`. The
endpoints retain the order you wrote.
The half-open interval `a..<b` is empty when `a >= b`. The closed
interval `a...b` is empty when `a > b`. `contains(_:)` takes a value of
type `T` and works for every `Comparable` type. It compares the value with
both bounds, so a NaN is in no range, and a range with a NaN bound contains
nothing, unlike in [a sort](prelude.md#nan). `exactCount()` needs integers and takes constant time. An empty
range has count `.some(0)`. A count too large for `Int` gives `nil`.

```finch
import ranges

func main() {
    let maximum = Int.max
    let last = maximum...maximum
    precondition(last.lowerBound == last.upperBound)
    precondition(last.contains(maximum))
    precondition(last.exactCount() == .some(1))
    precondition((0...maximum).exactCount() == nil)
    precondition((9..<3).isEmpty)
    precondition((2..<10).view().stepBy(3).toArray() == [2, 5, 8])
    precondition((2..<10).reversed().stepBy(3).toArray() == [9, 6, 3])
}
```

You can walk a range of any integer type, signed or unsigned. `for`,
`iter()`, `stream()` and the views all stop at the upper bound, even when it
is the largest value of the type.

```finch
import ranges

func main() {
    let low: UInt8 = 253
    var bytes: [UInt8] = []
    for byte in low...UInt8.max { bytes = bytes.appending(byte) }
    precondition(bytes == [253, 254, 255])
    precondition((low...UInt8.max).reversed().toArray() == [255, 254, 253])
    precondition(("a"..."f").contains("c") && !(0.25..<0.75).contains(0.75))
}
```

**Reject** walking a range of any other type. A `String` or a `Float64` has
no single next value. The error is at the range.

```finch,compile_fail
for name in "a"..."c" { print(name) }
```

```finch,compile_fail
let steps = (0.0...1.0).stream()
```

Use a `while` loop, or compute each value from an integer.

```finch
let steps = (0...4).stream().map { n in Float64(n) * 0.25 }.toArray()
assert(steps == [0.0, 0.25, 0.5, 0.75, 1.0])
```

**Reject** walking a range of an unknown type `T`, because `T` can be a
`String`.

```finch,compile_fail
func show<T: Display>(low: T, high: T) {
    for value in low...high { print(value) }
}
```

Take the values as a `Sequence` instead. The caller can then pass a range of
any integer type, an array or a view.

```finch
func show<S: Sequence>(_ values: S) where S.Item: Display {
    for value in values { print(value) }
}

func main() {
    let low: UInt8 = 1
    show(low...3)
    show(["a", "b"])
}
```

An API can take its limits as a range and read the bounds back.

```finch
func problem(_ value: Int, allowed: ClosedRange<Int>) -> String? {
    if allowed.contains(value) { return nil }
    return .some(f"must be from {allowed.lowerBound} to {allowed.upperBound}")
}

func main() {
    precondition(problem(7, allowed: 13...150) == .some("must be from 13 to 150"))
    precondition(problem(20, allowed: 13...150) == nil)
}
```

**Reject** `isEmpty` on a range of another type, such as `Float64`. Compare
its bounds instead.

```finch,compile_fail
let shares = 0.25...0.75
let none = shares.isEmpty
```

Array and integer range views support `reversed()` directly and step
by index or distance. Neither operation collects an intermediate array.
A forward-only cursor needs explicit collection to start at the end.

**Reject** reversing a view of a forward-only iterator. It has no way
to start at the last element.

```finch,compile_fail
import ranges
let cards = [1, 2, 3].iter()
let _ = cards.view().reversed()
```

To reverse just the remaining elements, collect them into an array.
Here the first card has already been drawn.

```finch
import ranges
let cards = [1, 2, 3].iter()
precondition(cards.next() == .some(1))
let remaining = cards.view().toArray()
precondition(remaining.reversed() == [3, 2])
precondition(cards.next().isNone)
```

## Opening a view

A `View<T>` is a `Sequence`. Its factory opens a task-local cursor for
each traversal, giving it fresh counters and window storage. An array
view keeps the captured value even if you reassign the array variable.
A cursor view shares the source position with its other aliases. The
difference is visible in this generic function.

```finch
import ranges

func firstPair<S: Sequence>(_ source: S) -> [S.Item] {
    source.view().take(2).toArray()
}

func main() {
    let values = [1, 2, 3]
    precondition(firstPair(values) == [1, 2])
    precondition(firstPair(values) == [1, 2])
    let saved = values.iter()
    precondition(firstPair(saved) == [1, 2])
    precondition(firstPair(saved) == [3])
}
```

Once a particular view cursor returns `nil` it stays exhausted. An
element of optional type can still be `.some(nil)`. A `Result.err`
is an ordinary element until you handle it.

## Choosing stages

| Stage | What one request consumes |
| --- | --- |
| `map`, `enumerated(start:)` | One value. The initial index defaults to zero. |
| `filter`, `compactMap` | Read up to the first match or end. |
| `take(n)`, `drop(n)` | Stop before requesting value n + 1, or skip up to n on first demand. A negative drop skips nothing. |
| `takeWhile`, `dropWhile` | Both read the first value that fails the predicate. Only `dropWhile` emits it. |
| `stepBy(k)` | Emit the first item, then skip k − 1 before each further request. |
| `chunked(size: k)` | Read up to k items, keeping the last short group. |
| `windows(size: k)` | Fill the first window, then read one new item each time. Only full windows are emitted. |
| `chain` | Open the second source after exhausting the first. |
| `zip` | Read the left side first, then the right. Stop as soon as either ends. |
| `flatMap` | Finish the current inner sequence before requesting another one. |

Nonpositive take counts, sizes and strides yield no values and never
open the source. Windows own their snapshots, so a retained window
stays unchanged. Window storage is proportional to its size. Other
stages retain just their counters, callbacks and active cursors.

For a single-pass zip the last left read matters. Zipping a cursor
over `[1, 2, 3]` with `["a"]` to exhaustion leaves 3 next on the left.
Breaking after the first pair leaves 2. An alias observes the same
position.

`first(where:)`, `contains`, `any` and `all` stop at the first decisive
item. `reduce`, `count()`, `toArray()`, `join` and `sorted()` drain the
input. The last one returns a sorted array. Put `take` before a filter
to bound input work, or after it to bound matches. An endless source
with no matches can keep a filter waiting forever.

## Scoped sources

Use `ranges.first(source, where: predicate)` or an ordinary loop on
any `Iterable`. For a pipeline, `ranges.stream(source)` opens its cursor
inside the consuming scope. The sequential stages above work on streams.
An early return, `break` or cancellation closes the local traversal and
drains its producers. A cursor supplied by the caller retains its position.

```finch
import ranges

func preview<S: Iterable>(_ source: S) -> [S.Item] {
    ranges.stream(source).take(2).toArray()
}

func main() {
    let buffered = [1, 2, 3, 4].stream().buffer(capacity: 1)
    precondition(preview(buffered) == [1, 2])
    let groups = buffered.chunked(size: 3).toArray()
    precondition(groups == [[1, 2, 3], [4]])
}
```

A stream with a task-local cursor or mutable callback stays in its
task. Concurrent stages such as `buffer` need a shareable source.
Use [stream buffering and batching](streams.md) for producer tasks or
time-based flushes. A stream may own producer tasks, so `stream.iter()`
is rejected. See [manual cursor use](streams.md#the-pull-model-iterablecursorin).
