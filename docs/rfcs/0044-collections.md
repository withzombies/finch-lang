# RFC 0044: Collections with a purpose, beside small native ones

**Status:** Accepted by Ryan on 26 December 2026. Built. *Today* describes the compiler at `cd8e5eee` (December 2026). Examples marked `ignore` show the accepted syntax and do not compile. Ryan asked for this on 26 December 2026, for a dictionary with a default, and for types of their own with explicit names "especially if it unlocks optimizations on our native types".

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

**There are five:** `DefaultDict`, `Deque`, `PriorityQueue`, `OrderedDict` and `OrderedSet`. They replace `Queue`, `Stack`, `Counter` and `MultiMap`, which no program we know uses. They are plain Finch, and a program can write the same ones. When this was proposed, such types copied everything on each change, and `Queue` had the fault. [RFC 0046](0046-library-updates-in-place.md) repaired that in the compiler.

**The native dictionary and set stay unordered, and show it.** Their order changes from build to build, so that no program can come to rely on it. Who needs an order says so with an ordered type.

## Motivation

**The containers we have are hard to use.** They are free functions with the type in each name:

```finch,ignore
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

**The order of a dictionary looks fixed.** The guide says never to rely on it, and nothing enforces that:

```finch
func main() {
    let birds = ["wren": 1, "owl": 2, "finch": 3, "kite": 4, "rook": 5]
    print(f"{birds.keys()!r}")
}
```

This printed `["finch", "kite", "rook", "wren", "owl"]` in every run, in debug and in release, and after a change to the source. `json.encode` writes the same order. The reason is that every table starts from one seed, a constant in the runtime. A test that depends on the order passes for years, until the table changes.

The constant has a second effect. Someone who sends keys to a server, in JSON or a form, can work out in advance which ones fall into the same place. Many such keys make each search slow. This follows from the source, and we did not try it.

## Guide-level explanation

| You need | Use |
| --- | --- |
| Items in order, added and removed at the end | `[T]` |
| A value for a key | `[K: V]` |
| To know whether something is in it | `Set<T>` |
| A value for a key, with a start value for new keys | `DefaultDict<K, V>` |
| To add and take at both ends | `Deque<T>` |
| Always the smallest item next | `PriorityQueue<T>` |
| Keys or items in the order they were added | `OrderedDict<K, V>`, `OrderedSet<T>` |
| One of these for several tasks | An actor or a `Mutex` that owns it |

### A dictionary with a default

```finch,ignore
var counts = collections.DefaultDict<String, Int>(fallback: 0)
for bird in ["wren", "owl", "wren"] {
    counts = counts.updating(bird) { n in n + 1 }
}
print(counts.value(for: "wren"))                 // 2
print(counts.value(for: "finch"))                // 0
print(counts.count)                              // 2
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
    if recent.count > 100 { recent = recent.removingFirst() }
}
```

### The smallest first

```finch,ignore
var due = collections.PriorityQueue<Reminder>()  // Reminder is Comparable by its time
due = due.adding(reminder)
if let next = due.first { due = due.removingFirst() }
```

Items that compare as equal come out in no fixed order. Add a number to the type if they need one.

### An order that counts

```finch,ignore
var fields = collections.OrderedDict<String, Int>()
fields = fields.inserting(3, forKey: "wren").inserting(1, forKey: "owl")
fields = fields.inserting(5, forKey: "wren")     // keeps its place
print(fields.keys())                             // wren, owl, in every build
```

A plain `[String: Int]` gives these keys in one order in this build and perhaps in another in the next. If a test fails for that reason, sort the keys or use the ordered type.

## Reference-level explanation

### The types

All are structs. Copies are cheap and independent, as for `[T]`.

| `DefaultDict<K: Hashable, V>` | |
| --- | --- |
| `DefaultDict(fallback: V)` | Empty, with this default |
| `value(for: K) -> V` | The value, or the default. Stores nothing |
| `updating(_: K, _: (V) -> V)` | Calls the closure once with the value or the default, and stores what it returns |
| `inserting(_: V, forKey: K)`, `removing(_: K)`, `containsKey(_: K)`, `keys()`, `values()`, `merging`, `mapValues`, `filter`, `count`, `isEmpty` | As for a dictionary. `mapValues` changes the default too |
| `entries() -> [K: V]` | The stored entries |

| `Deque<T>` | |
| --- | --- |
| `Deque()`, `Deque.from(items: [T])` | |
| `appending(_:)`, `prepending(_:)` | |
| `first`, `last` | `T?` |
| `removingFirst()`, `removingLast()` | An empty deque stays empty, as an array does |
| `item(at:)`, `updating(at:_:)`, `count`, `isEmpty`, `toArray()`, `iter()` and the other methods of an array | |

| `PriorityQueue<T: Comparable>` | |
| --- | --- |
| `PriorityQueue()`, `PriorityQueue.from(items: [T])` | The second takes linear time |
| `adding(_:)`, `first`, `removingFirst()` | `log n` steps for a change, one for a look |
| `count`, `isEmpty`, `toSortedArray()` | |

`OrderedDict<K, V>` has everything that `[K: V]` has, and `OrderedSet<T>` everything that `Set<T>` has, see [below](#a-variant-replaces-its-native-type-without-other-changes). They add `first` and `last`. A new key goes to the end and a known one keeps its place. Removing keeps the order of the rest. It leaves an empty place, and the entries move together once most places are empty. So a removal takes constant time on average.

The properties are not methods, and the function is `from(items:)`, because a struct with an `init` of its own loses the generated `copy`.

A union has the items of the first set and then the new ones of the second.

Rules:

1. **The default is a value and not a function.** A class instance as the default would be one object for every missing key. The documentation says so, and advises `inserting(Room(), forKey: name)`. A function would make the type impossible to compare and hard to share.
2. **If the closure of `updating` stops the task,** nothing is stored.
3. **Two are equal** if they hold the same items. How a deque or queue arranges them does not count. For `DefaultDict` the default counts too, and for the ordered types the order.
4. **They are `Send`** if their items are. `Debug` prints the items. `OrderedSet` has `Encode` and `Decode`, and so has `OrderedDict` with text keys. They keep their order. For this a `RecordDecoder` lists the names of its fields with `keys()`. The others have not: `entries()` and `toArray()` say what goes on the wire.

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

But the one expression copies a *list* that is stored under the key, as `MultiMap` does. So no form in plain Finch was right for both. [RFC 0046](0046-library-updates-in-place.md) repaired that in the compiler, for the types of every program.

**So nothing is added.** All five types are plain Finch over the public methods of `[T]` and `[K: V]`, and a program can write the same ones:

| Type | Made of |
| --- | --- |
| `DefaultDict` | A dictionary and the default |
| `Deque` | A ring in a `[T?]`, with a start and a length |
| `PriorityQueue` | A heap in a `[T]` |
| `OrderedDict` | The place of each key in a `[K: Int]`, and the keys and values in two arrays |
| `OrderedSet` | An `OrderedDict` without values |

**There is no native ring, no heap operation and no dense table in the runtime.** An earlier version of this text planned them. Ryan decided against them on 26 December 2026: no native buffers for users, and no builtin that only the standard library could use, because a program could then not write the same type. If a type copies, the repair belongs in the compiler, where every type gains. A program that needs a native buffer [wraps a Rust crate](../../guide/src/rust-interop.md).

### The order of the native types

1. **The seed changes the order.** Each table already stores its own seed. Only the place that supplies it changes, from a constant to a value of the program.
2. **In a debug build and in tests** the seed is made from the program, its profile and its target. An edit or another profile gives another order. The same build gives the same order in each run, so a failure can be repeated, and the same source still gives the same binary.
3. **In a release build** the seed is random at each start, because only that also protects a server.
4. **`FINCH_HASH_SEED=17`** fixes the seed for a run, to repeat a failure.
5. **It holds for everything that shows the order:** loops, `keys()`, `values()`, `toArray()`, `Debug` and JSON. JSON is not sorted in secret. Who signs or compares the text uses `OrderedDict`.
6. **All tables of one run share the seed.** The order can still differ between two equal dictionaries that were built in different ways, as today.

### For the whole machine

- **Parallel use.** They are values. Each task can have its own and combine them at the end, for example with `parReduce` and `merging`. To share one, an actor or a `Mutex` owns it. `sync.ConcurrentMap` stays the choice for many writers.
- **Tasks that move.** Nothing is tied to a thread, and no operation waits.
- **Memory.** A ring grows by doubling and does not shrink by itself, like an array. A deque does not limit itself. The example above shows the limit.
- **The short call is the good one.** That is why each of them has to pass the growth test.

### One trait for all of them

Five new types would each need `isEmpty`, `toArray`, `map` and the rest. A trait with default methods writes them once. This program compiles today:

```finch
trait Container: Sequence {
    var count: Int
    var isEmpty: Bool { self.count == 0 }
    func toArray() -> [Self.Item] {
        var out: [Self.Item] = []
        for item in self { out = out.appending(item) }
        return out
    }
}
impl<T> Container for [T] {}
impl<T: Hashable> Container for Set<T> {}

func describe<C: Container>(_ items: C) -> String where C.Item == Int {
    if items.isEmpty { "nothing" } else { f"{items.count} items, {items.toArray().sorted()!r}" }
}

func main() {
    print(describe([3, 1]))                      // 2 items, [1, 3]
    print(describe(Set.from([5])))               // 1 items, [5]
}
```

The rules:

1. **A container implements two things:** `iter()` from `Sequence`, and the property `count`, which stands in its struct. A prototype of the deque with only these had all the others.
2. **It gets** `isEmpty`, `toArray`, `contains`, `first(where:)`, `allSatisfy`, `forEach`, `map`, `filter`, `compactMap` and `reduce`. The three that give items return an array, as those of arrays do. A type can replace one by a faster version, as `OrderedSet` does with `contains`.
3. **The new types, `[T]`, `Set<T>` and `[K: V]` implement it.** The native types keep their own methods and pay nothing. Items of a dictionary are pairs.
4. **`Sequence` already gives** `for`, `streams.chain`, the functions of `ranges` and everything else that takes an `Iterable`. A parameter that is only read once should ask for `Iterable`, and for `Container` only if it needs the number of items or reads them twice.
5. **The other promises are the usual traits,** each if the items allow it: `Equatable`, `Hashable`, `Debug`, `Default`, `Send`, and `Encode` as listed above.

**There is no trait for changing.** `appending`, `inserting` and `adding` mean different things for a deque, a set and a priority queue, and a function that takes any of them could not say what it does. There is none for looking up a key either: a dictionary gives an optional and a `DefaultDict` a value. No function in `finch-wisps` is generic over a sequence today, so more traits would be guesses. A program can define its own for these types, because [whoever owns the trait may implement it](../../guide/src/traits-and-generics.md).

A trial with `appending` in a trait for arrays was refused with `E0272`: the compiler did not see that the item of `[T]` is `T`. That is a gap to repair, whether or not we want such a trait.

### A variant replaces its native type without other changes

Ryan's aim: "ideally we'd like to change Dict into OrderedDict as a drop in and have to change no other code", and the same for sets and arrays. So this has to work with only the type changed:

```finch,ignore
var rooms: OrderedDict<String, [Int]> = ["hall": [1]]    // was [String: [Int]]
rooms["hall"] = (rooms["hall"] ?? []) + [2]
for (name, visits) in rooms { print(f"{name}: {visits.count} of {rooms.count}") }

var waiting: Deque<Int> = [1, 2]                         // was [Int]
waiting += [3]
waiting[0] = 9
```

| Native | Variant | Added | Different on purpose |
| --- | --- | --- | --- |
| `[K: V]` | `OrderedDict<K, V>` | `first`, `last` | Order. Two are equal only in the same order |
| `Set<T>` | `OrderedSet<T>` | `first`, `last` | The same |
| `[T]` | `Deque<T>` | `prepending`, and a fast `removingFirst` | One more step to read an item by its index |
| `[K: V]` | `DefaultDict<K, V>` | `value(for:)`, `updating` | It has a default, so it starts with `DefaultDict(fallback:)` and not with a literal |

`PriorityQueue` replaces no native type and keeps its own few methods.

**Anyone can write such a type.** Ryan: "if someone wanted to do MyPersonalOrderedDefaultingDict they should be able to drop it in". So the variants of the standard library are ordinary Finch, over the same traits that every program has. The compiler knows none of them by name.

```finch,ignore
struct MyPersonalOrderedDefaultingDict<K: Hashable, V> {
    let fallback: V? = nil
    let order: [K] = []
    let map: [K: V] = [:]
    var count: Int { self.map.count }
}

impl<K: Hashable, V> Lookup for MyPersonalOrderedDefaultingDict<K, V> {
    func get(_ key: K) -> V? { self.map[key] ?? self.fallback }
}
impl<K: Hashable, V> Keyed for MyPersonalOrderedDefaultingDict<K, V> {
    func inserting(_ value: V, forKey key: K) -> Self { ... }
    func removing(_ key: K) -> Self { ... }
}
impl<K: Hashable, V> KeyedLiteral for MyPersonalOrderedDefaultingDict<K, V> {
    static func from(entries: [(K, V)]) -> Self { ... }
}
// and Sequence, for loops
```

**Built.** One program for each pair of types prints the same with both, and a test compares the list of all native members with those of the variant (`tests/drop_in.rs` and `stdlib_docs/variants.rs` of `finchc`). `MyPersonalOrderedDefaultingDict` around `OrderedDict` runs the same programs in `tests/library_subscripts.rs`. These forms still need another word than the type:

| Form | What happens |
| --- | --- |
| A literal with items as the default of a struct field or a parameter, or as a constant of a module | `E0301`, `E0405`. The empty literal works and means `T()` |
| `Bag<String>.from(...)` with `typealias Bag<T: Hashable> = Set<T>` | `E0358`. The native type has no static methods under another name. The variant has them |
| A change to a field of an object, or to a variable that a closure changes | In place since step 5 of RFC 0046, if the change is [quiet](../../guide/src/strings-and-collections.md#when-a-field-keeps-its-value) |

Before that, on 26 December 2026, such a type could do this:

| Form | Then | Needed |
| --- | --- | --- |
| `for (k, v) in rooms` | Works, with `Sequence` | |
| `rooms.count`, `rooms.isEmpty` | Works, as a computed property | A trait cannot ask for a property yet (`E0100`), so generic code cannot read it |
| `==`, `Debug`, `Encode` | Works, with their traits | |
| `rooms["hall"]`, `rooms["hall"] = x` | Refused, `E0342` | The traits `Lookup` and `Keyed` |
| `waiting[0]`, `waiting[0] = x` | Refused, `E0342` | The trait `Indexed` |
| `= ["hall": [1]]`, `= [:]`, `= [1, 2]` | Refused, `E0371` | The traits `KeyedLiteral` and `ListLiteral` |
| `waiting += [3]` | Refused, `E0331` | The trait `Addable` |
| Growing a list under a key in place | Copies the list each time | See below |

The traits:

| Trait | A type writes | The compiler then accepts | The type also gets |
| --- | --- | --- | --- |
| `Lookup` | `get(_:) -> Value?` | `x[key]` | `containsKey`, `get(_:default:)` |
| `Keyed: Lookup` | `inserting(_:forKey:)`, `removing(_:)` | `x[key] = v` | `merging`, and with `Sequence` also `keys` and `values` |
| `Indexed` | `item(at:) -> Item`, `replacing(at:with:)` | `x[i]`, `x[i] = v`, `x[i] += v` | `get(_:)`, `first`, `last` |
| `KeyedLiteral` | `static from(entries:)` | `["a": 1]` and `[:]` where this type is expected | |
| `ListLiteral` | `static from(items:)` | `[1, 2]` and `[]` where this type is expected | |
| `SetLiteral` | `static from(members:)` | `#{1, 2}` and `#{}` where this type is expected. Added on 27 December 2026 by [answer 199](questions.md), and `[1, 2]` still makes a set too | |
| `Addable` | `adding(_: Self)` | `a + b`, `a += b` | |

Rules:

1. **`[]` keeps its two meanings.** By key it gives an optional, by index the item. A type cannot choose another result, so a reader need not look it up. A type with a default may return that from `get`, and `(rooms["x"] ?? []) + [1]` still compiles.
2. **Each form stands for the method,** as `+` does for [number types](0041-operators-for-library-types.md). `x[key] = v` is `x = x.inserting(v, forKey: key)`.
3. **A literal takes another type only where one is written:** a declared type, a parameter, a field or a result. Without one it stays native. Nothing is converted, so a function that takes `[K: V]` still refuses the type of a library.
4. **A result keeps the kind** where the native method gives back its own type with the same items, such as `filter` or `merging`. `map`, `keys()` and `values()` give an array.
5. **The native types implement the traits too,** so one function can take both. A program with that has been run: `Keyed` for `[K: V]` and for a type of its own.

These traits replace the sentence above that there is none for changing or looking up. Each is there because a form of the language stands for it.

**Small traits that build on each other.** Ryan likes traits that compose, so each one stands for a single ability, and a function asks for those it needs, as in `<D: Lookup & Container>`. Three splits follow, and each has been tried in a program:

- **`Lookup` apart from `Keyed`.** Something can be read by key and not changed: settings, a layer of defaults over another one, a view of request headers. A `Layers<A, B>` of two `Lookup`s is one short type.
- **`Addable` apart from `Additive`.** This would change answer 99 of [RFC 0041](0041-operators-for-library-types.md), where `+` and `-` come together. That RFC was about numbers. A list or a text has no `-`. With `Additive: Addable`, every sign has one trait, `Joinable` is not needed, and one `total` adds distances, lists and texts.
- **`Container` is `Sequence` with a size,** as described above.

A trait is split only if a real type has one half without the other. `Equatable` and `Hashable`, or the reading and writing half of a codec, are at that point already.

**The price** is one `impl` block for each trait, because a block cannot hold the methods of a supertrait (`E0275`). That will be lifted (answer 143): `impl Keyed for X` may then hold `get` too, and today's `impl Additive` with both methods still compiles after the split.

**The speed is the hard part.** Setting `rooms["hall"] = (rooms["hall"] ?? []) + [2]` reads the list, changes it and stores it. For a native dictionary the compiler does this in place. For the type above it copies the list: 41, 48 and 66 million instructions for 2,000, 4,000 and 8,000 additions, against 38, 41 and 47. So the compiler has to hand the storage to the method, which is the third alternative [below](#rationale-and-alternatives). It then helps every type that a program defines, and `Deque` and the ordered types may need no native code at all. Without it a program is correct and slower. This needs its own RFC first.

**The alternative** was a second form of each native type inside the compiler. It would be fast at once, but only for our own types.

### Small additions to the native types

- **`a.merging(b) { old, new in old + new }`** decides for each key in both. The closure runs once for each such key, on the task of the caller, with the value of `a` first. Without it `b` wins, as today. Accepted by Ryan on 26 December 2026 ("yeah probably").
- **`Set.filter`,** and **`min()` and `max()` for arrays** of `Comparable` items, giving `T?`. Dictionaries and arrays have `filter`, and today the smallest item needs a sort.

### What goes

- `Queue`, `Stack`, `Counter`, `MultiMap` with their 24 functions, and `mem.RingBuffer`. A stack is an array. A counter is a `DefaultDict` with 0, or `collections.frequencies`. A multimap is a `DefaultDict` with `[]`.
- The second copy of each array function that is in `iter` and in `collections`, such as `groupBy`, `frequencies` and `chunked`. They stay in `collections`. `iter` keeps what works on cursors and streams.

## Drawbacks

- **More to learn.** The table in the guide has to carry this.
- **Plain Finch takes more steps than a native buffer would.** Each slot of a deque is an optional, and an ordered dictionary holds each key twice. There is no unsafe code in return (decided on 26 December 2026).
- **`counts.updating(bird) { n in n + 1 }` is longer** than Python's `counts[bird] += 1`.
- **Code that uses the removed functions stops compiling.** We know of none.

## Rationale and alternatives

**Do nothing.** Then `Queue` keeps its fault. At the least it should be repaired or removed.

**Plain Finch only.** Tried, see the numbers. A deque of class instances in plain Finch behaved exactly as today's `Queue` does.

**Make the compiler hand the storage to a method,** so that `x = x.method()` never copies. It would help every type that a program defines, and these three would need no native code. It is a larger change to when values end, near one that [RFC 0033](0033-updates-through-a-variable.md) turned down. If it comes, the operations here can be replaced without a change for programs. I would write it up separately.

**`[]` for `DefaultDict`,** so that `counts[bird] += 1` works. The shortest form, and the compiler could give it to this one type. It hides that a missing key is possible, and the other types would ask for it next. Ryan prefers explicit names.

**`d[key, default: 0] += 1` on every dictionary,** as in Swift. Turned down by Ryan on 26 December 2026 in favor of a type. The default would stand at each place, and two places could differ.

**An order for every dictionary,** as in Python. Each one would carry it, see the table above. Ryan decided for separate types. The TOML module keeps such a table itself. It stays, since the table is a field of a class, where a library type copied on every change when this was decided, and it reads entries by index.

**A new order for each loop,** as in Go. The strongest sign, but a failure is hard to repeat, and a loop needs a random number.

**Sorted dictionaries, linked lists, sets of bits.** No use found. A linked list is slower than a deque in nearly every use *(from memory)*. `sync.Cache` already covers a cache that forgets.

**A separate package,** as Swift does. A queue is needed too often for that.

## Prior art

| System | What it does | What it teaches |
| --- | --- | --- |
| **Python** | [`defaultdict`](https://docs.python.org/3/library/collections.html#collections.defaultdict) calls a function for a missing key, and the value "is inserted in the dictionary". `get` ignores it. `Counter` gives 0 and [`deque`](https://docs.python.org/3/library/collections.html#collections.deque) can limit its length. Taking from the front of a list costs "`O(n)` memory movement" | The names people know. Reading must not insert, and all ways to read must agree. |
| **Python**, dictionaries | They [keep the order of insertion](https://docs.python.org/3/library/stdtypes.html#dict), and `OrderedDict` has ["become less important"](https://docs.python.org/3/library/collections.html#collections.OrderedDict) | The opposite choice. It is pleasant, and every dictionary carries it. |
| **Swift** | Array, set and dictionary in the language. [`Deque`, `Heap` and ordered types](https://github.com/apple/swift-collections) in a package, the deque as a ring buffer with value semantics | The same three needs, and the same structure for a deque. |
| **Python**, traits | [`collections.abc`](https://docs.python.org/3/library/collections.abc.html) lists what each kind of collection must have and what it then gets. A `Sequence` with two methods gets five more | The model for `Container`. Python also has traits for changing, which we leave out. |
| **Swift**, traits | `Sequence`, `Collection` and several below it. One of its authors [regrets `Sequence`](https://belkadan.com/blog/2021/08/Swift-Regret-Sequence/), which is the base and also what `for` uses: "It's not good at either of those things" | Our split is already there: a `Cursor` moves, a `Sequence` opens one. `Container` adds that it can be read again and has a size. |
| **Rust**, traits | [Removed its collection traits](https://rust-lang.github.io/rfcs/0235-collections-conventions.html) before version 1: they were "anemic" beside the methods of the types, and "a trait is 'forever'" | The strongest reason for one small trait and not five. The methods here are defaults and not a second, smaller list. |
| **Scala**, traits | Version 2.13 rebuilt its collections and [removed `CanBuildFrom`](https://www.scala-lang.org/blog/2018/06/13/scala-213-collections.html), which let `map` give back the same kind of collection | `map` gives an array. Whoever wants a deque says so. |
| **Go**, order | Since version 1 the order is ["defined to be unpredictable, even if the same loop is run multiple times"](https://go.dev/doc/go1#iteration), because tests passed "on one machine but break on another" | The reason for the changing order here, in their words. |
| **Swift**, order | A ["per-execution random seed"](https://github.com/swiftlang/swift-evolution/blob/main/proposals/0206-hashable-enhancements.md), and [`SWIFT_DETERMINISTIC_HASHING`](https://forums.swift.org/t/psa-the-stdlib-now-uses-randomly-seeded-hash-values/10789) turns it off | Random by default, with a way to repeat a run. |
| **Rust and Python**, seeds | Rust's is ["randomly seeded"](https://doc.rust-lang.org/std/collections/struct.HashMap.html) against attacks with chosen keys. Python's [text hashes](https://docs.python.org/3/using/cmdline.html#cmdoption-R) too, for "protection against a denial-of-service" | A fixed seed is the exception today, and we have it. |
| **Rust** | [Eight collections](https://doc.rust-lang.org/std/collections/index.html), and the advice "you should probably just use `Vec` or `HashMap`". `entry(key).or_insert(0)` names an entry once | A short table that sends most readers to the native types. |
| **Kotlin** | [`withDefault`](https://kotlinlang.org/api/core/kotlin-stdlib/kotlin.collections/with-default.html) works only through `getValue`. With `[]` the same map [prints `null`](https://discuss.kotlinlang.org/t/map-withdefault-not-defaulting/7691) | A default that some reads ignore is worse than none. Hence a type without `[]`. |
| **Go** | A slice serves as a queue *(from memory)*. `container/heap` needs five methods from the user, and a [proposal for a real type](https://github.com/golang/go/issues/47632) is open | Do not ship half of a heap. |
| **Erlang** | [`queue`](https://www.erlang.org/doc/apps/stdlib/queue.html) is two lists, with constant cost on average. Even its length takes linear time | Two lists are enough where every value is immutable. Our `Queue` copied this, and here the storage is counted and shared. |
| **Java** | Added [a common type for ordered collections](https://openjdk.org/jeps/431) in version 21, since `List` and `Deque` had no shared way to ask for the first item | Use one name for one thing from the start: `first`, `removingFirst`, `appending`. |

## Verification

- **Results** against a simple model, with random operations: an array for the deque, a sorted array for the queue, a plain dictionary for the default. In debug and release, with numbers, texts, class instances and optionals.
- **Copies:** after `b = a`, a change to `a` leaves `b` alone, for each operation.
- **Growth:** every operation in a loop on a local variable, a field and an entry, at two sizes, for numbers **and class instances**. Twice the work may cost at most 2.5 times the instructions. **A type that fails this does not land,** and it does not get native code either.
- **`Container`:** one test runs the same checks on every type that implements it, against the array of its items.
- **Order:** the program above gives different orders in debug, in release and after an edit, and the same order twice in one debug build. The same source gives the same debug binary twice. The tests of the standard library, the examples and `finch-wisps` pass with 20 different seeds. This will find tests that rely on the order today.
- **Unsafe code:** there is none, since the native ring, the heap operation and the dense table were dropped on 26 December 2026. A type that copies becomes a small program with its numbers in the report, and the compiler is repaired.
- **Lost items:** objects with a `drop` method are each released once.

## Plan

0. **Updates in place for library types,** and then the traits for `[]`, literals and `+`. *Done*, in the form of answer 156: `Keyed` asks for `updating(_:_:)` and `removing(_:)`, `Indexed` for `item(at:)` and `updating(at:_:)`. The [guide](../../guide/src/traits-and-generics.md#brackets-and-literals) has the rules. `keys` and `values` stay with each type, because a trait cannot ask for `Sequence` in one method. A type of a library still cannot be the default of a struct field or a parameter through a literal, because a constant runs no code. Collections in fields of objects are copied until step 5 of RFC 0046. The native code that steps 3 to 6 once planned was dropped on 26 December 2026, see [above](#what-the-compiler-and-runtime-add).
1. **Small additions:** `merging` with a rule, `Set.filter`, `min` and `max`. Remove `Stack`, `Counter`, `MultiMap` and the doubled functions. *Done.*
2. **The changing order.** Early, because every later test then runs with it. Repair the tests that it breaks. *Done.* The rules are in the [guide](../../guide/src/strings-and-collections.md#make-ordering-explicit). `Hasher()` starts with the seed too, and a hash of several words mixes each of them well enough that chosen keys do not collide.
3. **`Container`** and **`DefaultDict`** over the existing update of an entry. *Done.* `count` is a property that a type writes in its struct.
4. **`Deque`,** a ring in an array. Remove `Queue` and `mem.RingBuffer`, and tell the authors of `finch-wisps` which places can use it. *Done,* with `+`.
5. **`OrderedDict` and `OrderedSet`.** *Done,* but the TOML module keeps its own table, see the alternative about an order for every dictionary.
6. **`PriorityQueue`.** Last, because no program here needs one yet. *Done.*

Each step can land alone and updates the guide, the reference and the skill for agents.

## Unresolved questions

None.

Ryan answered on 26 December 2026:

- **129,** the three types with named operations: yes.
- **130,** removing `Queue`, `Stack`, `Counter`, `MultiMap` and `mem.RingBuffer`: yes.
- **131,** `DefaultDict` without `[]`: yes.
- **132,** ordered types: add `OrderedDict` and `OrderedSet` now. The native ones stay unordered, "and ideally the order would change slightly each build or between release and debug so no one can rely on it".
- **133,** doubled functions of `iter` and `collections` stay only in `collections`: yes.
- **134,** `filter` for sets, `min()` and `max()` for arrays: yes.
- **135,** a random seed at each start of a release program, one seed for each build in debug and tests: yes.
- **138,** variants as a second form of the native types in the compiler: no. They must be possible as a library, and every program can write its own.
- **137,** `[]` for `Deque` and `OrderedDict`, to read and to replace, with the meaning it has for arrays and dictionaries: yes. Sets and `PriorityQueue` get none. For `DefaultDict` see answer 140.
- **136,** one trait `Container` for the common methods: yes.
- **140,** `[]` for `DefaultDict` as an optional, and `value(for:)` for the default: yes. This replaces answer 131.
- **141,** `Lookup`, `Keyed`, `Indexed`, `KeyedLiteral`, `ListLiteral` and `Addable` with fixed meanings: yes. This replaces answer 99 of RFC 0041.
- **142,** updates in place for library types first, with an RFC of their own: yes.
- **143,** one `impl` block may hold the methods of the supertraits: yes.

## Future possibilities

- A sorted dictionary for ranges of keys.
- The compiler change under *Alternatives*, as an RFC of its own.

## What was checked

**Run** on macOS arm64 (laptop, release, one run for each number, instructions and not time): all tables, with prototypes of the deque and the dictionary in plain Finch. A prototype of the heap in plain Finch grew well for numbers, 68 million instructions for 80,000 items, and copied for class instances, 349,000 million.

**Counted** with a text search that sees one line at a time, so the numbers are close and not exact.

The fixed order was seen in two runs each of a debug and a release build and in a build after adding a comment, and in the output of `json.encode`.

**Read:** `stdlib/core/queues_and_bags.finch`, the layout in `crates/finch-rt/src/collections/table.rs` and `BufferHeader`, and the linked pages.

**Guessed:** that a method of one expression over the new operations never copies class instances. A prototype that only adds at one end and removes there supports it. How `updating` is best expressed for the compiler was not tried. The dense table and the seed were not tried. The gain of a single lookup, Linux and wall-clock times were not measured.

## References

- [RFC 0043 on array operators](0043-array-operators.md), [RFC 0033 on changing a stored collection](0033-updates-through-a-variable.md), [RFC 0029 on the cache](0029-sync-cache.md), [RFC 0012 on lazy operations](0012-ranges.md)
- [Collections in the guide](../../guide/src/stdlib/collections.md) and [Strings and collections](../../guide/src/strings-and-collections.md)
