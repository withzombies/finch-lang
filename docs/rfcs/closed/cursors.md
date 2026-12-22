# RFC — Iterables and cursors in Finch

**Status** — Implemented. See [pull iteration and manual reads](../../../guide/src/stdlib/streams.md#manual-reads-and-cleanup).
Standard collections implement `Sequence`. Cursors return themselves
from `iter()`, including through generic helpers. Streams require a
traversal scope. A cursor borrowed by `withCursor` cannot escape that
call or cross a task boundary.

The [semantic checks](../../../crates/finch-sema/tests/sequence_and_cursor.rs)
and [native regressions](../../../crates/finchc/tests/ergo_compiler_e2e.rs)
cover generic construction, aliases, Unicode and unordered collections,
exhaustion, early exit and stream cleanup. Custom cursor authors are
responsible for keeping `next()` exhausted. *Today* refers to the
historical baseline `1a4f209`. *Proposed* describes the implemented API.

## Pass a collection to start over or a cursor to resume

*Proposed.* In `let it = items.iter()`, `items` is the collection.
Each call on a standard collection gives you a fresh iterator.
Finch calls that object a **cursor**. Calling `it.iter()` gives you
the very same object, at the same position. This is the rule behind
[Python’s `iter()`](https://docs.python.org/3/library/stdtypes.html#iterator-types).

Here a manual read gets `10`, a loop breaks at `20` and a generic
helper returns at `30`. What is left for the last loop?

```finch
func first<S: Iterable>(_ source: S) -> S.Item? {
    for item in source {
        return .some(item)
    }
    return nil
}

func main() {
    let items = [10, 20, 30, 40]
    let it = items.iter()
    let alias = it.iter()

    print(it.next().unwrapOr(0))       // 10
    for n in alias {
        print(n)                       // 20
        break
    }
    print(first(it).unwrapOr(0))       // 30
    for n in it { print(n) }           // 40

    precondition(alias.next().isNone)
    precondition(first(it).isNone)
    precondition(first(items) == .some(10))
}
```

The last loop prints only `40`. Both names now refer to an exhausted
cursor. The array still contains all four numbers, so `first(items)`
starts at `10` again.

| Python | Proposed Finch | Effect |
| --- | --- | --- |
| `it = iter(items)` | `let it = items.iter()` | Open a fresh position on the array. |
| `iter(it) is it` | `let alias = it.iter()` | Share the position. No read or rewind. |
| `next(it)` | `it.next()` | Consume one item. Finch returns `.some(item)`. |
| `for n in it:` | `for n in it { … }` | Continue at the next unread item. |
| `StopIteration` | `nil` | Further reads stay exhausted. |

Finch uses the [one-argument form](https://docs.python.org/3/library/functions.html#iter)
as its model. If the items are optional, `.some(nil)` counts as one
item. Only the outer `nil` ends the loop.

**Today** the array method is `items.cursor()`. The compiler rejects
`for n in it` on that cursor and `first(it)` even with today’s longer
return type. The proposal replaces the zero-argument array method
with `.iter()` and lets every cursor work in both places.

## A standard trait for `.iter()`

*Proposed.* Put `.iter()` on a standard trait called `Sequence`.
A generic function can then use the same method on an array, an
already open cursor or [a collection you wrote](#make-your-own-type-iterable).

```finch,ignore
pub trait Sequence {
    associatedtype Iter: Cursor
    func iter() -> Self.Iter
}
```

`Iter` names the kind of cursor you get back. Finch infers it from
the return type of `iter()`. Two rules connect this trait to Finch’s
[existing traits](../../../guide/src/stdlib/prelude.md#iterable-and-cursor).

1. **Implement `Cursor` to keep a position.** Supply `next()`.
   Finch supplies `Sequence` for you. Its `iter()` returns `self`.
2. **Implement `Sequence` to supply a position.** Supply `iter()`.
   Finch supplies `Iterable` for you. When a loop asks for a cursor,
   it calls `iter()` once.

A source that starts worker tasks implements `Iterable` directly.
That gives the workers a scope in which to run. An ordinary collection
author never needs to handle that scope.

| If the function needs to… | Use this bound | Examples of valid arguments |
| --- | --- | --- |
| Loop with `for x in items` | `S: Iterable` | An array, a cursor or a stream |
| Get a cursor with `items.iter()` | `S: Sequence` | An array, a cursor or `InputFiles` |
| Advance the caller’s position with `it.next()` | `C: Cursor` | An array cursor or an open stream cursor |

### One helper for a collection and its cursor

*Proposed.* Read at most two items at a time. Calling `next()` only
while there is room avoids pulling a third item by mistake.

```finch
func take<S: Sequence>(_ items: S, count: Int) -> [S.Item] {
    let it = items.iter()
    var result: [S.Item] = []
    while result.count < count {
        guard let item = it.next() else { break }
        result = result.appending(item)
    }
    return result
}

func main() {
    let items = [10, 20, 30]
    precondition(take(items, count: 2) == [10, 20])
    precondition(take(items, count: 2) == [10, 20])

    let it = items.iter()
    precondition(take(it, count: 2) == [10, 20])
    precondition(take(it, count: 2) == [30])
    precondition(it.next().isNone)
}
```

With the array, both calls get `[10, 20]`. With its cursor the second
call gets only `[30]`. `S.Item` is the [type of one item](#name-the-item-directly),
here `Int`. The same function works for other item types.

**Which collections get `.iter()`?** Include arrays, dictionaries,
sets, strings, their UTF-8 and scalar views, both kinds of range,
queues, stacks and ring buffers. Each call opens an independent
traversal. Keep the [usual item types and order](../../../guide/src/stdlib/prelude.md#iterable-and-cursor).
A string yields one `String` per grapheme cluster. A dictionary yields
`(key, value)` pairs. Sets and dictionaries remain unordered.

`Sequence` alone promises neither a fixed order nor a second pass.
A cursor is itself a `Sequence`. An array cursor keeps a snapshot
of the array it started with. If the caller later reassigns the
array, the old cursor still reads the original elements.

A [stream](#manual-reads-from-a-stream) needs a scope to open.
Use `stream.withCursor { it in take(it, count: 2) }` so any workers
have a definite stopping point.

This proposal is independent of [actors](actors-and-sharing.md)
and [noncopyable types](noncopyable-types.md).

## Write the loop once

*Today.* A `for` loop evaluates the source once and asks it for a
cursor with `cursor(in:)`. The loop supplies a scope to track any work
it starts. Each call to `next()` returns an item wrapped in `.some`
or `nil` at the end.

Here `S` stands for the whole source. Counting only requires
`S: Iterable`, so the same function accepts arrays, streams and ranges.

```finch
func itemCount<S: Iterable>(_ source: S) -> Int {
    var count = 0
    for _ in source { count += 1 }
    return count
}

func main() {
    let files = ["readme.md", "input.txt", "other.txt"]
    precondition(itemCount(files) == 3)
    precondition(itemCount(files.stream()) == 3)
    precondition(itemCount(4..<9) == 5)
}
```

In `for _ in source`, the underscore discards the item. Counting
consumes the entire input. Use it on finite sources, and use an
array’s `count` property when you already have an array. Under this
proposal `itemCount(it)` counts the remaining items and exhausts `it`.

The current compiler [skips items in some loops](#compiler-and-runtime-work)
over sets, dictionaries and string views. The examples here use
sources verified in debug and release builds.

### When the loop needs strings

*Today.* A command-line tool needs the first text file in a list.
`hasSuffix` needs a string, so the function states that requirement
in a `where` clause.

```finch
func firstTextFile<S: Iterable>(_ files: S) -> String? where S.Iter.Item == String {
    for name in files {
        if !name.hasSuffix(".txt") { continue }
        return .some(name)
    }
    return nil
}

func main() {
    let files = ["readme.md", "input.txt", "other.txt"]
    let stream = files.stream().buffer(capacity: 1)
    precondition(firstTextFile(files) == .some("input.txt"))
    precondition(firstTextFile(stream) == .some("input.txt"))
    precondition(firstTextFile(["readme.md"]).isNone)
}
```

The first call sets `S` to `[String]` and the second to `Stream<String>`.
`S.Iter` names the cursor type the source provides. `S.Iter.Item`
names the type of one item from that cursor. In both calls that type
is `String`, so `name.hasSuffix(".txt")` works.

**Reject** `firstTextFile([1, 2])`. The array is iterable, but its items
are integers and have no `hasSuffix` method.

Take `[String]` when you need array operations such as indexing. Take
`Stream<String>` when you need stream operations such as `buffer`.
If all you do is loop, `S: Iterable` lets the caller use either one
without collecting a stream into an array.

### Let the caller choose the test

*Today.* A general search can also work with numbers. Its caller
supplies a function that decides whether to accept each item.

```finch
func firstMatch<S: Iterable>(
    _ source: S,
    _ accepts: (S.Iter.Item) -> Bool
) -> S.Iter.Item? {
    for item in source {
        if accepts(item) { return .some(item) }
    }
    return nil
}

func main() {
    let files = ["readme.md", "input.txt", "other.txt"]
    let path = firstMatch(files) { name in name.hasSuffix(".txt") }
    let id = firstMatch(1...5) { number in number > 3 }
    print(path.unwrapOr("missing"))  // input.txt
    print(id.unwrapOr(0))            // 4
    let empty: [Int] = []
    precondition(firstMatch(empty) { n in n > 3 }.isNone)
}
```

The first call passes each `String` to the test and returns a `String?`.
The second passes each `Int` and returns an `Int?`. The empty input
returns `nil` without calling the test. Both searches stop at the first
match. A source need not have a known length or support a second pass.

### Name the item directly

*Proposed.* The programmer writing `firstMatch` never handles a cursor.
Let `S.Item` mean the type of the loop variable whenever `S: Iterable`.
The function body and all call sites stay the same.

```finch
func firstMatch<S: Iterable>(
    _ source: S,
    _ accepts: (S.Item) -> Bool
) -> S.Item? {
    for item in source {
        if accepts(item) { return .some(item) }
    }
    return nil
}
# func main() {
#     let files = ["readme.md", "input.txt", "other.txt"]
#     let path = firstMatch(files) { name in name.hasSuffix(".txt") }
#     let id = firstMatch(1...5) { number in number > 3 }
#     precondition(path == .some("input.txt"))
#     precondition(id == .some(4))
# }
```

The filename helper’s constraint becomes `where S.Item == String`.
The compiler derives `S.Item` from `S.Iter.Item`. An author who implements
`Iterable` supplies just one cursor type and never has to declare the
item type a second time. Existing `C.Item` for `C: Cursor` keeps its
meaning.

## Make your own type iterable

*Proposed.* Suppose the tool should ignore filenames that start
with a dot. Put that policy in a type called `InputFiles`. The only
iteration method its author writes is `iter()`.

```finch
import iter

struct InputFiles {
    let paths: [String]
}

impl Sequence for InputFiles {
    func iter() -> iter.PullSource<String> {
        let all = iter.pullFromArray(self.paths)
        return iter.pullFilter(all) { name in !name.hasPrefix(".") }
    }
}

func main() {
    let files = InputFiles(paths: [".notes.txt", "readme.md", "input.txt"])
    let it = files.iter()
    for name in it {
        print(name)                 // readme.md
        break
    }
    print(it.next().unwrapOr(""))   // input.txt
    for name in files { print(name) }  // readme.md, input.txt
}
```

[`iter.pullFromArray`](../../../stdlib/iter/iter.finch) opens a fresh
position. `pullFilter` skips hidden names as it reads. Its result,
`iter.PullSource<String>`, already implements `Cursor`. Finch infers
`InputFiles.Iter` from the method and `InputFiles.Item` from the
cursor. That makes `take(files, count: 1)` and `firstTextFile(files)`
work without another implementation.

### Try the rule with today’s compiler

*Today.* You can test the idea with a local trait. This complete
program supplies the `Sequence` declaration and the `impl Iterable`
block by hand. In the proposal Finch supplies both. The first call
prints `readme.md` and the loop starts fresh, printing `readme.md`
and `input.txt`.

```finch
import iter

trait Sequence {
    associatedtype Iter: Cursor
    func iter() -> Self.Iter
}

struct InputFiles {
    let paths: [String]
}

impl Sequence for InputFiles {
    func iter() -> iter.PullSource<String> {
        let all = iter.pullFromArray(self.paths)
        return iter.pullFilter(all) { name in !name.hasPrefix(".") }
    }
}

impl Iterable for InputFiles {
    func cursor(in scope: Scope) -> iter.PullSource<String> {
        let _ = scope
        return self.iter()
    }
}

func readOne<S: Sequence>(_ items: S) -> S.Iter.Item? {
    let it = items.iter()
    return it.next()
}

func main() {
    let files = InputFiles(paths: [".notes.txt", "readme.md", "input.txt"])
    print(readOne(files).unwrapOr("missing"))
    for name in files { print(name) }
}
```

### A cursor that returns itself

At `1a4f209` a class implemented both `Cursor` and `Iterable`.
Implementing `Cursor` now supplies `Sequence` and `Iterable` automatically.
This countdown shares one position between a manual read, a loop
that breaks, a function that returns and a final loop.

```finch
class Countdown {
    var left: Int
}

impl Cursor for Countdown {
    func next() -> Int? {
        if self.left <= 0 { return nil }
        let n = self.left
        self.left -= 1
        return .some(n)
    }
}

func first<S: Iterable>(_ source: S) -> S.Iter.Item? {
    for item in source {
        return .some(item)
    }
    return nil
}

func main() {
    let it = Countdown(left: 4)
    let alias = it.iter()
    print(it.next().unwrapOr(0))        // 4
    for n in alias {
        print(n)                        // 3
        break
    }
    print(first(it).unwrapOr(0))        // 2
    for n in it { print(n) }            // 1
    precondition(it.next().isNone)
    precondition(first(alias).isNone)
}
```

This prints `4, 3, 2, 1`. Finch supplies `iter()` and `cursor(in:)`,
both returning `self`. Declaring another `impl Iterable for Countdown`
would conflict with the automatic implementation.

## Let a parser and a loop share a position

The [command-line parser](../../../stdlib/cli/cli.finch) has its own
`ArgCursor`. It encounters `--output` in the loop, reads one extra
argument for its value, then continues with the remaining arguments.

*Proposed.* Use `C: Cursor` when the body must call `next()` itself.
The same `it` also works on the right of `in`.

```finch
func readOutput<C: Cursor>(_ it: C) -> Result<String, String> where C.Item == String {
    for flag in it {
        if flag == "--output" {
            guard let path = it.next() else { return .err("Missing output path") }
            return .ok(path)
        }
    }
    return .err("Missing --output")
}

func main() {
    let args = ["-v", "--output", "data.json", "input.txt", "other.txt"]
    let it = args.iter()
    precondition(readOutput(it) == .ok("data.json"))
    for name in it { print(name) }    // input.txt, other.txt
    precondition(it.next().isNone)
    precondition(readOutput(["--output"].iter()) == .err("Missing output path"))
    precondition(readOutput(["-v"].iter()) == .err("Missing --output"))
}
```

| Operation | Items consumed | Next unread item |
| --- | --- | --- |
| `for flag in it` | `-v`, `--output` | `data.json` |
| `it.next()` inside the loop | `data.json` | `input.txt` |
| `return .ok(path)` | None | `input.txt` |
| `for name in it` in the caller | `input.txt`, `other.txt` | None |

A loop must finish the current body before it asks for another item.
Reading ahead through the same cursor could steal the flag’s value.

**Reject** `readOutput(args)`. An array can start an iteration, but it
has no current position to advance. Pass `args.iter()` or save that
cursor in a variable if the caller needs the rest.

## What survives an early exit

**The cursor has already advanced past the item you see in the loop.**
A `break` exits that loop. A `return` exits the function. Both release
the loop’s reference to the cursor without putting the item back.
If you saved the cursor and it can read independently of the loop’s
scope, its next read picks up where you left off.

### Does another loop start over?

The next loop calls `cursor(in:)` again. The source decides whether
to create a new cursor, reuse an existing one or refuse a second pass.
The proposal settles the case where the source is itself a cursor.
It always returns itself, including after exhaustion.

*Today.* In `visit` the first loop prints a number and breaks. Then
each call to `first` opens a loop and returns from inside it. All
three reads use the same source. The `iter.lazyIterable` wrapper lets
us test the shared position on the current compiler.

```finch
import iter

func first<S: Iterable>(_ source: S) -> S.Iter.Item? {
    for item in source {
        return .some(item)
    }
    return nil
}

func visit<S: Iterable>(_ source: S) where S.Iter.Item == Int {
    for n in source {
        print(n)
        break
    }
    if let n = first(source) { print(n) }
    if let n = first(source) { print(n) }
}

func main() {
    let values = [10, 20, 30]
    let saved = iter.pullFromArray(values)
    let shared = iter.lazyIterable { saved }
    let buffered = values.stream().buffer(capacity: 1)

    visit(values)    // 10, 10, 10
    visit(shared)    // 10, 20, 30
    visit(buffered)  // 10, 10, 10
    precondition(first(shared).isNone)
}
```

| Source | First loop, `break` | Second loop, `return` | Third loop, `return` | Why |
| --- | ---: | ---: | ---: | --- |
| `values` | 10 | 10 | 10 | Each loop gets a fresh array cursor. |
| `shared` | 10 | 20 | 30 | Every loop gets `saved`. Each read advances it. |
| `buffered` | 10 | 10 | 10 | Each loop opens a new buffer over the same array snapshot. |

*Proposed.* The three calls become `visit(values)`, `visit(values.iter())`
and `visit(buffered)`. The outputs stay the same. The middle case
needs no wrapper. To restart, ask the array for a new cursor. Calling
`iter()` on the old cursor would give you the old position.

A generic function that needs two passes should ask for a source it
knows can replay, such as an array, or save the items during the first
pass. Neither `Iterable` nor `Sequence` guarantees a second pass.

### Who stops the producer?

A loop owns [the work started for that traversal](../../../guide/src/stdlib/streams.md#early-exit-producer-draining).
On exit Finch cancels those producers and waits for them to finish.
That wait is called *draining*. It does not read the remaining items.
In the example, the producer may already have queued `20`. The next
loop starts at `10` because the [array can be read again](../../../crates/finch-rt/src/stream/lazy.rs).
A [buffer](../../../crates/finch-rt/src/stream/par_stage.rs) cannot rewind a
live feed or recover data already read from it.

- `continue` keeps the same traversal open. A `break` in a nested loop
  leaves the outer loop running.
- If `?` propagates an error while processing `20`, a saved cursor over
  `[10, 20, 30]` is already past `20`. Its next read yields `30`.
- A reference to a cursor cannot keep a finished scope’s producers
  running. If you need to pause and resume a live feed, keep both
  reads inside one traversal, such as the proposed [`withCursor` block](#proposed-method).

### Why a database query was the tricky case

Consider a driver that delivers one row at a time. After reading
the first row and breaking, can the caller commit the transaction?

- **The caller kept the query.** Suppose the query remembers that it
  has started but holds no cursor reference. If the loop held the last
  reference, releasing it can end the active read. The driver can refuse
  a second traversal of that query. Keeping the query alone gives no
  way to resume.
- **The caller kept the cursor.** If the cursor owns the live read
  independently of the loop’s scope, it can still deliver the next
  row. The driver may report a busy connection until the caller
  finishes reading or releases the last reference.

This illustrates the cost of preserving a saved cursor. Finch’s current
[`QueryResult.rows`](../../../stdlib/sql/sql.finch) is an array of rows the
driver has already collected. Looping over that array again starts at
the first row.

## Manual reads from a stream

Starting a loop over an array needs just an index and the data. A
buffered stream can start a worker that reads ahead. A cursor held
by the caller should survive `break`, and a worker needs a definite
point at which to stop. The rule is simple. **The operation that
starts the producer is responsible for stopping it.**

| Expression in the proposal | What owns the work? |
| --- | --- |
| `for n in buffered` | The loop opens the stream. Leaving that loop stops and drains its producers. |
| `buffered.withCursor { it in … }` | The block opens the stream. Several loops and helpers can use `it` until the block ends. |
| `for n in it` or `first(it)` | The caller already has a cursor. The inner loop borrows the current position. It starts no new producer and cannot shut down the caller’s producer. |

### Proposed method

Give `Iterable` the method `func withCursor<R>(_ body: (Self.Iter) -> R) -> R`.
Here two reads share one buffered traversal. There is still work to
stop when the block returns.

```finch
func main() {
    let buffered = [10, 20, 30, 40, 50].stream().buffer(capacity: 1)
    let result = buffered.withCursor { it in
        for n in it {
            print(n)                    // 10
            break
        }
        return it.next()                // .some(20)
    }
    precondition(result == .some(20))
}
```

The inner `break` leaves the buffer open. Returning from the block
ends the traversal. A producer might be waiting for room to write
`40`. Waiting for it to finish without first stopping it could block
forever. Use the [cleanup rules of `for`](../../../guide/src/stdlib/streams.md#early-exit-producer-draining)
on normal exit, early return, a propagated error or cancellation.

### When is a scope needed?

- `values.iter()` opens an independent array cursor. `it.iter()`
  returns an existing cursor with exactly its original lifetime.
- Use `S: Sequence` for `items.iter()`. If a helper also needs
  to work directly with streams, use `S: Iterable` and open one
  traversal with `source.withCursor`. A loop alone needs no setup.
- Keep [`cursor(in:)`](../../../guide/src/stdlib/streams.md#the-pull-model-iterablecursorin)
  for code that supplies a scope explicitly. Only `for` supplies one
  implicitly. The new `withCursor` method creates its own scope and
  calls `cursor(in:)` once. It runs the body once on the caller’s
  task and permits `next()` to suspend.
- **Reject** `buffered.iter()`. Its type can start producers. A bare
  reference gives no point at which to wait for them. Use `for` or
  `withCursor`. This applies to `Stream<T>` even when a particular
  pipeline happens to be lazy.

### What the compiler rejects

**Proposed.** Reject `let saved = buffered.withCursor { it in it.iter() }`.
The returned value would still be the borrowed cursor. Apply the
same rule to a saved closure, a field or an iterable that captures it.
Returning an independently owned item is fine.

**Today and proposed.** A cursor stays on its task. Reject a child
that tries to advance it, even if the parent waits. Read an item on
the parent and send that item if its type permits sharing.

```finch,compile_fail
func main() {
    let cursor = [10, 20].iter()
    par let n = cursor.next()
    print(n.unwrapOr(0))
}
```

## Alternatives and tradeoffs

**Why another trait?** Adding `iter()` to every `Iterable` would
let a stream start workers without saying who stops them. Giving
only built-in collections an `iter()` method would leave generic
functions and user collections out. `Sequence` names exactly what
`take` needs. Most helpers can keep using `Iterable`.

Keeping only `S.Iter.Item` would avoid a change to type checking.
Using `S.Item` keeps details of the cursor out of function signatures.
[Swift’s `Sequence`](https://github.com/swiftlang/swift/blob/main/stdlib/public/core/Sequence.swift#L321-L326)
and [Rust’s `IntoIterator`](https://doc.rust-lang.org/std/iter/trait.IntoIterator.html)
both name the element type on the source and require its iterator to
yield that type. Finch can derive the name from the cursor it already
knows about.

Allowing only `for` to recognize a `Cursor` would leave `first(it)`
and `itemCount(it)` broken. Making cursors iterable resolves all three
uses. Making cursors noncopyable would still leave the question of
who stops a blocked producer.

[Swift’s iterator contract](https://github.com/swiftlang/swift/blob/main/stdlib/public/core/Sequence.swift#L109-L115)
allows advancing one copy to invalidate another. [Rust’s `by_ref()`](https://doc.rust-lang.org/std/iter/trait.Iterator.html#method.by_ref)
lets a consumer borrow an iterator for a prefix and leave the rest
for the owner. Finch can support that second pattern with ordinary
class references on one task.

## Compiler and runtime work

### Connect the standard traits

1. Give every `C: Cursor`, including a generic parameter, `Sequence`
   with `C.Iter = C`. Calling `it.iter()` returns `it` without a read,
   allocation, rewind or change of owner. Resolve `C.Item` from
   `Cursor` first to avoid circular lookup.
2. Give every `S: Sequence` the existing `Iterable` implementation.
   Its `cursor(in:)` forwards to `self.iter()` exactly once. Both
   traits agree on `S.Iter`. A generic `S: Iterable` alone supplies
   neither `iter()` nor `next()`. Recognize these standard traits
   by declaration, including through imports.
3. Reject conflicting implementations. A cursor cannot supply a
   replacement `iter()` that starts over. A `Sequence` cannot give
   loops a different `cursor(in:)`. Point to the redundant method
   and suggest removing it or using a separate collection type.
4. Replace the zero-argument array `cursor()` with `iter()`. Adopt
   `Sequence` for the standard collections and `iter.PullIterable`.
   Keep `iter.lazyIterable` for factories. Let `iter.PullSource` go
   straight into loops. Keep `Stream<T>` on `Iterable`.
5. Require `next()` to keep returning `nil` after exhaustion. Check
   each standard cursor and document this rule for authors of custom
   cursors, including closure-backed sources. Keep `.some(nil)`
   distinct. Update the guide, editor completions and diagnostics
   together. Add no keyword or free function.

### Check the existing implementation

**Resolve the item type once.** Use the [loop type checker](../../../crates/finch-sema/src/infer.rs)
and [associated type lookup](../../../crates/finch-sema/src/traits.rs) to
give `S.Item` and `S.Iter.Item` the same meaning in return types,
closures and `where` clauses. If another bound also supplies `Item`
and the two types may differ, diagnose the ambiguity and suggest
`S.Iter.Item` for the loop element. Keep cursor selection and generated
code unchanged for this spelling change.

**Resolve the item in a direct call too.** At `1a4f209`, with
`let it = iter.pullFromArray(["readme.md"])`, comparing
`it.next() == .some("readme.md")` reports `E0371` and expects an
unresolved `T`. Assigning `let name: String? = it.next()` and
comparing `name` works. Test both forms with a generic cursor.

**Check the loop against the source.** In native debug and release
tests at `1a4f209`, both a direct loop and [`itemCount`](#write-the-loop-once)
visited zero items for these nonempty sources.

| Source | Expected visits | Observed visits |
| --- | ---: | ---: |
| `Set.from([1, 2, 3])` | 3 | 0 |
| `["a": 1, "b": 2, "c": 3]` | 3 | 0 |
| `"a😎".utf8` | 5 | 0 |
| `"a😎".scalars` | 2 | 0 |

The [loop compiler](../../../crates/finch-mir/src/lower_hir/stmt.rs) can
emit an empty loop when it cannot find the cursor or `next` method.
Implement the missing paths and report a diagnostic for any unresolved
operation. Test both direct and generic loops against the expected
items, since two incorrect loops can agree.

**Test items created by `next()`.** A separate debug test used a
custom cursor with an integer index. It built the filenames
`input-1.txt` through `input-3.txt` by string interpolation. A loop
that printed the first name and broke worked. A loop that printed
all three stopped after the first with an ARC double-release error.
Check ownership of the cursor and returned strings on both paths.

**Generic cursor creation.** At `1a4f209` the following program type-checked
but `finchc dump-mir` showed `const null` in place of the cursor. Both
generic and concrete array parameters now yield `10`.

```finch
func manualFirst<S: Iterable>(_ source: S) -> Int? where S.Iter.Item == Int {
    withScope { scope in
        let it = source.cursor(in: scope)
        return it.next()
    }
}

func main() {
    precondition(manualFirst([10, 20]) == .some(10))
}
```

### Preserve the owner of each traversal

When lowering a loop, distinguish opening a producer from receiving
an existing cursor. [Loop cleanup](../../../crates/finch-mir/src/lower_hir/fn_lower.rs)
closes only the stream handle that traversal opened and drains only
its scope. An inner loop over the caller’s cursor releases its local
reference. Never mark that cursor exhausted on `break` or `return`.
Apply the same rule to nested `withCursor` calls on an existing cursor.

**Use the same cleanup as `for`.** The [compiler](../../../crates/finch-mir/src/lower_hir/stmt.rs)
already selects different operations for arrays, streams and user types.
Reuse that selection and the loop’s cleanup paths for `withCursor`.
Recognize the standard method by declaration. Keep `Scope` out of user
helper signatures and require no new method from collection authors.

**Check the lifetime at both ends.** A factory must keep any cursor
that depends on the new scope from leaking through the source itself.
Track the callback’s borrowed reference through assignments, helper
calls, fields, returned items and captures. Reject any escape of the
borrow, including one through a copied struct. Keep `Cursor` task-local
even for a class with only immutable fields. A caller cannot use the
[actor RFC’s `move`](actors-and-sharing.md#what-a-move-consumes) to
transfer a cursor to another task.

**Preserve the [cursor optimization](../../../crates/finch-mir/src/passes/cursor_sroa.rs).**
When the compiler can replace an array or range cursor with local
variables, keep one shared index, the array snapshot where applicable,
and the loop’s cancellation checks.

## Checking the proposal

The [iteration checks](../../kani-regressions.md#language-and-library-regressions) cover early
exit and list the native regressions for generic cursors.

Run both commands from the repository root.

```sh
finch doctest docs/rfcs/closed/cursors.md --run
finch doctest docs/rfcs/closed/cursors.md --run --release
```

The `finch` examples exercise manual and generic iteration. The
`finch,compile_fail` example rejects a cross-task read. The checker
skips incomplete `finch,ignore` excerpts. The full acceptance criteria
also cover producer shutdown and the lifetime of saved cursors.

| Case | Required outcome |
| --- | --- |
| Pass an array, a saved cursor and `InputFiles` to `take` | Check two independent array reads, two consecutive cursor reads and the filtered filenames. Zero requested items must cause zero calls to `next()`. |
| Use only `C: Cursor`, only `S: Sequence` and only `S: Iterable` | Verify the method table above. Reject a conflicting implementation, a direct `buffered.iter()` and any escape of a borrowed cursor. |
| Interleave `it.next()`, `for n in it.iter()` and `first(it)` on the same cursor | See `10, 20, 30, 40` once each. Observe no new allocation or read when asking the cursor for itself. Repeat on an array cursor, a `PullSource` and a user class. |
| Ask for more items after exhaustion, then open a fresh cursor | Every old alias stays exhausted. The fresh array cursor sees the first element. Check `.some(nil)` separately from `nil`. |
| Read a flag’s value inside a loop and pass the remainder back to the caller | Consume `data.json` once. Print `input.txt` and `other.txt`. Reject a bare array passed to `readOutput`. |
| Break out of an inner loop over a borrowed stream cursor | Read `20` next in the owning block. Close and drain the producer only when that block ends. Reject an escaping `it.iter()`. |
| Run `firstMatch` on strings and integers and call `firstTextFile` with integers | Infer `String?` and `Int?` for the two searches. Reject the filename call at its argument. |
| Loop twice over `InputFiles`, then over a shared `PullSource` | Restart the first source. Resume the second at the next unread item. Check that `continue` advances once and `break` never requests another item. |
| Open each standard collection twice and compare manual reads with `for` | Check independent positions against known items, including graphemes, bytes and scalars. Compare unordered sources without assuming an order. Test `cursor(in:)` generically on a stream too. |
| Use `visit` with an array, one saved cursor and a buffered array | Match the [three expected sequences](#does-another-loop-start-over) in debug and release, including with a worker limit of one. Read the saved cursor directly after both kinds of exit. |
| Propagate an error on `20` or break out of an inner loop | Resume the saved cursor at `30`. Keep an enclosing stream running after the inner `break`. |
| Stop reading a full one-slot buffer by returning, propagating an error with `?` or cancelling | Wake and drain the blocked producer once. Test with one worker and verify an unrelated sibling can still finish. |
