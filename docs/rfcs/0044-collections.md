# RFC 0044: Collections with a purpose, beside small native ones

**Status:** Proposed, not implemented. *Today* describes the compiler at `cd8e5eee` (December 2026). Examples marked `ignore` show the proposed syntax and do not compile. Ryan asked for this on 26 December 2026, for a dictionary with a default, and for types of their own with explicit names "especially if it unlocks optimizations on our native types".

## Summary

`[T]`, `[K: V]` and `Set<T>` stay small and fast. What they do badly gets a type of its own in `collections`, with named operations:

```finch,ignore
import collections

var rooms = collections.DefaultDict<String, [Int]>(fallback: [])
rooms = rooms.updating("a") { guests in guests + [7] }

var waiting = collections.Deque<Job>()
waiting = waiting.appending(job)
waiting = waiting.removingFirst()
```

**I recommend three types:** `DefaultDict`, `Deque` and `PriorityQueue`. They replace `Queue`, `Stack`, `Counter` and `MultiMap`, which no program we know uses. A few new operations in the compiler or runtime do the work, because the same types written in plain Finch copy everything on each change. That was measured, and today's `Queue` has the fault.

## Motivation

**The containers we have are hard to use.** They are free functions with the type in each name:

```finch
import collections

func main() {
    let waiting = collections.queueEnqueue(collections.queueFrom(["Ada", "Lin"]), "Ray")
    let (rest, first) = collections.queueDequeue(waiting)
    print(f"{first!r} {collections.queueToArray(rest)!r}")
}
```

A text search over the standard library, the examples and `finch-wisps` finds them only in their own file and tests. `mem.RingBuffer` is the same. Meanwhile programs build the behavior by hand:

| Written by hand | Found | Trouble |
| --- | --- | --- |
| `d[k] = (d[k] ?? []).appending(x)` and the like | 19 | The entry stands twice |
| `xs = xs.dropFirst(1)` or `removingFirst()`, for queues and for parts of a path | 11 | Copies the rest each time. That matters for long queues only |
| `keys().sorted()`, for a fixed order | 21 | Fine for output |

**The slow forms look right.** Instructions in millions for a whole run, less an empty run of about 35. The size doubles from left to right, so good code doubles and bad code grows fourfold:

| Work | 20,000 | 40,000 | 80,000 |
| --- | --- | --- | --- |
| Array as a queue, `dropFirst(1)` | 339 | 1,288 | 4,983 |
| `collections.Queue` of numbers | 16 | 34 | 72 |
| List per key, plain dictionary | 29 | 60 | 119 |
| List per key, `collections.MultiMap` | 123 | 407 | 1,425 |

**`collections.Queue` fails for class instances.** Here with a tenth of the work, two added and one taken per round:

| Work | 2,000 | 4,000 | 8,000 |
| --- | --- | --- | --- |
| `Queue` of numbers | 1 | 4 | 9 |
| `Queue` of class instances | 159 | 621 | 2,455 |

The guide describes the cause under [Strings and collections](../../guide/src/strings-and-collections.md): a method with a longer body copies if the variable is local and holds class instances. A library cannot ask its callers to know that.

## Guide-level explanation

| You need | Use |
| --- | --- |
| Items in order, added and removed at the end | `[T]` |
| A value for a key | `[K: V]` |
| To know whether something is in it | `Set<T>` |
| A value for a key, with a start value for new keys | `DefaultDict<K, V>` |
| To add and take at both ends | `Deque<T>` |
| Always the smallest item next | `PriorityQueue<T>` |
| One of these for several tasks | An actor or a `Mutex` that owns it |

### A dictionary with a default

```finch,ignore
var counts = collections.DefaultDict<String, Int>(fallback: 0)
for bird in ["wren", "owl", "wren"] {
    counts = counts.updating(bird) { n in n + 1 }
}
print(counts.value(for: "wren"))                 // 2
print(counts.value(for: "finch"))                // 0
print(counts.count())                            // 2
```

**Reading never adds an entry.** In Python it does, so looking at a key changes the size. Here `value(for:)` gives the default and leaves the dictionary alone. `containsKey` tells the two cases apart, and `entries` gives the plain dictionary, for JSON or a loop.

**Reject** `counts["wren"]`:

```text
error[E0342]: type `DefaultDict<String, Int>` does not support subscript indexing
  = help: use `value(for:)` to read and `updating(_:_:)` to change an entry
```

The first line exists today. The help is new. `[]` on a plain dictionary gives an optional, and a second meaning would have to be remembered at each place.

### Both ends

```finch,ignore
var recent = collections.Deque<String>()
for line in lines {
    recent = recent.appending(line)
    if recent.count() > 100 { recent = recent.removingFirst() }
}
```

### The smallest first

```finch,ignore
var due = collections.PriorityQueue<Reminder>()  // Reminder is Comparable by its time
due = due.adding(reminder)
if let next = due.first() { due = due.removingFirst() }
```

Items that compare as equal come out in no fixed order. Add a number to the type if they need one.

## Reference-level explanation

### The types

All are structs. Copies are cheap and independent, as for `[T]`.

| `DefaultDict<K: Hashable, V>` | |
| --- | --- |
| `DefaultDict(fallback: V)` | Empty, with this default |
| `value(for: K) -> V` | The value, or the default. Stores nothing |
| `updating(_: K, _: (V) -> V)` | Calls the closure once with the value or the default, and stores what it returns |
| `inserting(_: V, forKey: K)`, `removing(_: K)`, `containsKey(_: K)`, `keys()`, `values()`, `count()`, `isEmpty()` | As for a dictionary |
| `entries() -> [K: V]` | The stored entries |

| `Deque<T>` | |
| --- | --- |
| `Deque()`, `Deque(from: [T])` | |
| `appending(_:)`, `prepending(_:)` | |
| `first()`, `last()` | `T?` |
| `removingFirst()`, `removingLast()` | An empty deque stays empty, as an array does |
| `count()`, `isEmpty()`, `toArray()`, `iter()` | |

| `PriorityQueue<T: Comparable>` | |
| --- | --- |
| `PriorityQueue()`, `PriorityQueue(from: [T])` | The second takes linear time |
| `adding(_:)`, `first()`, `removingFirst()` | `log n` steps for a change, one for a look |
| `count()`, `isEmpty()`, `toSortedArray()` | |

Rules:

1. **The default is a value and not a function.** A class instance as the default would be one object for every missing key. The documentation says so, and advises `inserting(Room(), forKey: name)`. A function would make the type impossible to compare and hard to share.
2. **If the closure of `updating` stops the task,** nothing is stored.
3. **Two are equal** if they hold the same items. How a deque or queue arranges them does not count. For `DefaultDict` the default counts too.
4. **They are `Send`** if their items are. `Debug` prints the items. There is no `Encode`: `entries()` and `toArray()` say what goes on the wire.

### Why separate types keep the native ones fast

| Behavior | What it would cost inside the native type |
| --- | --- |
| Taking from the front | An array keeps its length, its capacity and the elements after them. A start offset would add a step to every `xs[i]` |
| A remembered order of keys | A dictionary keeps three columns: state, key and value. An order is a fourth, for every dictionary, and more work for a removal |
| A default | A field in every dictionary, and `d[k]` with two result types |

### What the compiler and runtime add

A library method updates in place if it is one expression that ends in a built-in update. With a longer body it often copies. The prototype shows both, with 1,000 keys and 2,000, 4,000 and 8,000 updates, less an empty run:

| `updating` for a count, plain Finch | Instructions, millions |
| --- | --- |
| One expression | 1, 4, 7 |
| Four statements | 29, 68, 146 |
| Plain dictionary, by hand | 1, 1, 5 |

But the one expression copies a *list* that is stored under the key, as `MultiMap` does. So no form in plain Finch is right for both. The types are therefore thin, one expression for each method, over these operations:

1. **Change an entry,** `[K: V]` with a key, a default and a closure. It takes the value out, calls the closure and puts the result back. The compiler does this today for `d[k] = f(d[k] ?? x)`, and the first step is to use that. A runtime operation that looks the key up once instead of twice can follow, if it measures well.
2. **A ring,** a new native buffer for `Deque`: a start, a length and elements that wrap around. It shares the code for elements, ownership and growth with arrays.
3. **Move an element up or down a heap,** in an array that nobody else holds.

They are internal. A program sees the three types.

### For the whole machine

- **Parallel use.** They are values. Each task can have its own and combine them at the end, for example with `parReduce` and `merging`. To share one, an actor or a `Mutex` owns it. `sync.ConcurrentMap` stays the choice for many writers.
- **Tasks that move.** Nothing is tied to a thread, and no operation waits.
- **Memory.** A ring grows by doubling and does not shrink by itself, like an array. A deque does not limit itself. The example above shows the limit.
- **The short call is the good one.** That is the reason for the native operations.

### Small additions to the native types

- **`a.merging(b) { old, new in old + new }`** decides for each key in both. The closure runs once for each such key, on the task of the caller, with the value of `a` first. Without it `b` wins, as today. Accepted by Ryan on 26 December 2026 ("yeah probably").
- **`Set.filter`,** and **`min()` and `max()` for arrays** of `Comparable` items, giving `T?`. Dictionaries and arrays have `filter`, and today the smallest item needs a sort.

### What goes

- `Queue`, `Stack`, `Counter`, `MultiMap` with their 24 functions, and `mem.RingBuffer`. A stack is an array. A counter is a `DefaultDict` with 0, or `collections.frequencies`. A multimap is a `DefaultDict` with `[]`.
- The second copy of each array function that is in `iter` and in `collections`, such as `groupBy`, `frequencies` and `chunked`. They stay in `collections`. `iter` keeps what works on cursors and streams.

## Drawbacks

- **More to learn.** The table in the guide has to carry this.
- **A new native buffer is unsafe code.** It needs proofs, Miri and mutations. This is the largest cost.
- **`counts.updating(bird) { n in n + 1 }` is longer** than Python's `counts[bird] += 1`.
- **Code that uses the removed functions stops compiling.** We know of none.

## Rationale and alternatives

**Do nothing.** Then `Queue` keeps its fault. At the least it should be repaired or removed.

**Plain Finch only.** Tried, see the numbers. A deque of class instances in plain Finch behaved exactly as today's `Queue` does.

**Make the compiler hand the storage to a method,** so that `x = x.method()` never copies. It would help every type that a program defines, and these three would need no native code. It is a larger change to when values end, near one that [RFC 0033](0033-updates-through-a-variable.md) turned down. If it comes, the operations here can be replaced without a change for programs. I would write it up separately.

**`[]` for `DefaultDict`,** so that `counts[bird] += 1` works. The shortest form, and the compiler could give it to this one type. It hides that a missing key is possible, and the other types would ask for it next. Ryan prefers explicit names.

**`d[key, default: 0] += 1` on every dictionary,** as in Swift. Turned down by Ryan on 26 December 2026 in favor of a type. The default would stand at each place, and two places could differ.

**A type for a remembered order,** `OrderedDict`. The TOML module keeps such a table itself, and HTTP headers have their own because names repeat. No program asked for it. It can be added later without touching the others.

**Sorted dictionaries, linked lists, sets of bits.** No use found. A linked list is slower than a deque in nearly every use *(from memory)*. `sync.Cache` already covers a cache that forgets.

**A separate package,** as Swift does. A queue is needed too often for that.

## Prior art

| System | What it does | What it teaches |
| --- | --- | --- |
| **Python** | [`defaultdict`](https://docs.python.org/3/library/collections.html#collections.defaultdict) calls a function for a missing key, and the value "is inserted in the dictionary". `get` ignores it. `Counter` gives 0 and [`deque`](https://docs.python.org/3/library/collections.html#collections.deque) can limit its length. Taking from the front of a list costs "`O(n)` memory movement" | The names people know. Reading must not insert, and all ways to read must agree. |
| **Python**, dictionaries | They [keep the order of insertion](https://docs.python.org/3/library/stdtypes.html#dict), and `OrderedDict` has ["become less important"](https://docs.python.org/3/library/collections.html#collections.OrderedDict) | The opposite choice. It is pleasant, and every dictionary carries it. |
| **Swift** | Array, set and dictionary in the language. [`Deque`, `Heap` and ordered types](https://github.com/apple/swift-collections) in a package, the deque as a ring buffer with value semantics | The same three needs, and the same structure for a deque. |
| **Rust** | [Eight collections](https://doc.rust-lang.org/std/collections/index.html), and the advice "you should probably just use `Vec` or `HashMap`". `entry(key).or_insert(0)` names an entry once | A short table that sends most readers to the native types. |
| **Kotlin** | [`withDefault`](https://kotlinlang.org/api/core/kotlin-stdlib/kotlin.collections/with-default.html) works only through `getValue`. With `[]` the same map [prints `null`](https://discuss.kotlinlang.org/t/map-withdefault-not-defaulting/7691) | A default that some reads ignore is worse than none. Hence a type without `[]`. |
| **Go** | A slice serves as a queue *(from memory)*. `container/heap` needs five methods from the user, and a [proposal for a real type](https://github.com/golang/go/issues/47632) is open | Do not ship half of a heap. |
| **Erlang** | [`queue`](https://www.erlang.org/doc/apps/stdlib/queue.html) is two lists, with constant cost on average. Even its length takes linear time | Two lists are enough where every value is immutable. Our `Queue` copied this, and here the storage is counted and shared. |
| **Java** | Added [a common type for ordered collections](https://openjdk.org/jeps/431) in version 21, since `List` and `Deque` had no shared way to ask for the first item | Use one name for one thing from the start: `first`, `removingFirst`, `appending`. |

## Verification

- **Results** against a simple model, with random operations: an array for the deque, a sorted array for the queue, a plain dictionary for the default. In debug and release, with numbers, texts, class instances and optionals.
- **Copies:** after `b = a`, a change to `a` leaves `b` alone, for each operation.
- **Growth:** every operation in a loop on a local variable, a field and an entry, at two sizes, for numbers **and class instances**. Twice the work may cost at most 2.5 times the instructions. **A type that fails this does not land.**
- **Unsafe code:** proofs for the ring at the wrap and while it grows, with a mutation for each, and Miri with both borrow models.
- **Lost items:** objects with a `drop` method are each released once.

## Plan

1. **Small additions:** `merging` with a rule, `Set.filter`, `min` and `max`. Remove `Stack`, `Counter`, `MultiMap` and the doubled functions.
2. **`DefaultDict`,** over the existing update of an entry. Then look at the single lookup.
3. **`Deque`** with its native ring. Remove `Queue` and `mem.RingBuffer`, and change the places in `finch-wisps` that take from the front.
4. **`PriorityQueue`.** Last, because it has the weakest case: no program here needs one yet. Skip it if step 3 shows that the element moves need much more code.

Each step can land alone and updates the guide, the reference and the skill for agents.

## Unresolved questions

- **129. Should `collections` get `DefaultDict`, `Deque` and `PriorityQueue`, with named operations?** I recommend yes, in that order.
- **130. Should `Queue`, `Stack`, `Counter`, `MultiMap` and `mem.RingBuffer` go?** I recommend yes.
- **131. Should `DefaultDict` stay without `[]`?** I recommend yes.
- **132. Should an `OrderedDict` wait until a program needs it?** I recommend yes.
- **133. Should the array functions that `iter` and `collections` both have stay only in `collections`?** I recommend yes.
- **134. Should sets get `filter`, and arrays `min()` and `max()`?** I recommend yes.

## Future possibilities

- `OrderedDict`, and a sorted dictionary for ranges of keys.
- The compiler change under *Alternatives*, as an RFC of its own.

## What was checked

**Run** on macOS arm64 (laptop, release, one run for each number, instructions and not time): all tables, with prototypes of the deque and the dictionary in plain Finch. A prototype of the heap in plain Finch grew well for numbers, 68 million instructions for 80,000 items, and copied for class instances, 349,000 million.

**Counted** with a text search that sees one line at a time, so the numbers are close and not exact.

**Read:** `stdlib/core/queues_and_bags.finch`, the layout in `crates/finch-rt/src/collections/table.rs` and `BufferHeader`, and the linked pages.

**Guessed:** that a method of one expression over the new operations never copies class instances. A prototype that only adds at one end and removes there supports it. How `updating` is best expressed for the compiler was not tried. The gain of a single lookup, Linux and wall-clock times were not measured.

## References

- [RFC 0043 on array operators](0043-array-operators.md), [RFC 0033 on changing a stored collection](0033-updates-through-a-variable.md), [RFC 0029 on the cache](0029-sync-cache.md), [RFC 0012 on lazy operations](0012-ranges.md)
- [Collections in the guide](../../guide/src/stdlib/collections.md) and [Strings and collections](../../guide/src/strings-and-collections.md)
