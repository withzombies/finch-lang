# Collections & Containers

[API reference](../api/index.md) · [`collections`](../api/collections.md) · [`prelude`](../api/prelude.md)

Finch's core collections—`Array<T>`, `Dictionary<K, V>` (`Map<K, V>`), and `Set<T>`—are **copy-on-write value types**. Copying a collection shares its backing buffer in O(1); updating methods return a replacement value. Assigning it back to the variable, field, element or entry it came from [updates the buffer in place](../strings-and-collections.md) if nothing else holds it.

> **Guide:** See [UTF-8 Strings and Copy-on-Write Collections](../strings-and-collections.md) for an introduction to collection literals, value semantics, and explicit ordering.

---

## Ordering Guarantees

Finch makes collection ordering explicit:

| Collection | Iteration Order | Notes |
| :--- | :--- | :--- |
| `Array<T>` (`[T]`) | Index order (`0..<count`) | Preserves exact insertion/index order. |
| `Dictionary<K, V>` (`[K: V]`) | **Unordered** | The order [changes from build to build](../strings-and-collections.md#make-ordering-explicit). |
| `Set<T>` | **Unordered** | The same. Sort with `.toArray().sorted()` when the order counts. |
| `Deque<T>` | Front to back | |
| `OrderedDict<K, V>`, `OrderedSet<T>` | The order in which the keys were added | A known key keeps its place. |
| `DefaultDict<K, V>`, `PriorityQueue<T>` | **Unordered** | `PriorityQueue.toSortedArray()` gives the items in order. |
| `Array.parMap` | **Completion order** | Workers deliver results as they finish; pass `limit:` to bound concurrency. |
| `Array.parMapOrdered` | Index order (`0..<count`) | Workers run concurrently while preserving exact input index order. |

---

## `Array<T>` (`[T]`)

Ordered, dynamically sized, copy-on-write sequence.

- **Construction**: `[1, 2, 3]`, empty typed literal `let xs: [Int] = []`, or `Array<Int>()`.
- **`Send`**: `Send` when `T: Send`.
- **Traits**: `Sequence` and `Iterable` (yields `T`), and conditionally `Equatable`, `Hashable`, `Comparable`, `Debug`, `Encode`, `Decode` when `T` conforms.

### Properties & Indexing

| Member | Type | Description |
| :--- | :--- | :--- |
| `count` | `Int` | Number of elements. |
| `isEmpty` | `Bool` | `true` when `count == 0`. |
| `first` | `T?` | First element, or `nil` if empty. |
| `last` | `T?` | Last element, or `nil` if empty. |
| `xs[i]` | `T` | Bounds-checked subscript (traps if out of bounds). |

### Element Access & CoW Updates

| Method | Signature | Description |
| :--- | :--- | :--- |
| `get` | `func get(_ index: Int) -> T?` | Checked access returning `nil` when `index` is out of bounds. |
| `slice` | `func slice(_ range: Range<Int>) -> [T]` | Returns a new array containing elements in `range`. |
| `appending` | `func appending(_ value: T) -> [T]` | Returns an array with `value` appended at the end. |
| `appending` | `func appending(contentsOf other: [T]) -> [T]` | Returns an array with all elements of `other` appended. |
| `inserting` | `func inserting(_ value: T, at index: Int) -> [T]` | Inserts `value` at `index`. |
| `replacing` | `func replacing(at index: Int, with value: T) -> [T]` | Replaces the element at `index` with `value`. |
| `removing` | `func removing(at index: Int) -> [T]` | Removes the element at `index`. |
| `removingFirst` | `func removingFirst() -> [T]` | Removes the first element. |
| `removingLast` | `func removingLast() -> [T]` | Removes the last element. |

### Searching, Transforming & Sorting

All synchronous higher-order callbacks (`map`, `filter`, `compactMap`, `flatMap`, `reduce`, `forEach`, `contains(where:)`, `first(where:)`, `last(where:)`, `firstIndex(where:)`, `lastIndex(where:)`, `allSatisfy`, `sorted(by:)`, `sorted(byKey:)`) are **non-escaping** and run on the current task, so they can freely read and mutate local `var` bindings.

| Method | Signature | Description |
| :--- | :--- | :--- |
| `contains` | `func contains(_ value: T) -> Bool` | Linear membership check (requires `T: Equatable`). |
| `contains` | `func contains(where predicate: (T) -> Bool) -> Bool` | `true` if any element satisfies `predicate`. |
| `first` | `func first(where predicate: (T) -> Bool) -> T?` | First element matching `predicate`, or `nil`. |
| `last` | `func last(where predicate: (T) -> Bool) -> T?` | First match scanning from the end. |
| `firstIndex`, `lastIndex` | `(of: T) -> Int?` or `(of: T, in: Range<Int>) -> Int?` | Original index of an equal element. Requires `T: Equatable`. |
| `firstIndex`, `lastIndex` | `(where: (T) -> Bool) -> Int?` or `(where: (T) -> Bool, in: Range<Int>) -> Int?` | Original index of a matching element. No equality bound. |
| `prefix`, `suffix` | `(_ count: Int) -> [T]` | Keep the first or last `count` elements. |
| `dropFirst`, `dropLast` | `(_ count: Int = 1) -> [T]` | Skip the first or last `count` elements. |
| `hasPrefix`, `hasSuffix` | `(_ other: [T]) -> Bool` | Compare the corresponding end with `other`. Requires `T: Equatable`. |
| `splitOnce`, `splitLast` | `(separator: T) -> ([T], [T])?` | Split at the first or last equal element and omit the separator. Requires `T: Equatable`. |
| `allSatisfy` | `func allSatisfy(_ predicate: (T) -> Bool) -> Bool` | `true` if every element satisfies `predicate` (`true` on empty array). |
| `forEach` | `func forEach(_ body: (T) -> Void)` | Invokes `body` for each element in index order. |
| `map` | `func map<U>(_ transform: (T) -> U) -> [U]` | Maps each element to `U` in index order. |
| `filter` | `func filter(_ predicate: (T) -> Bool) -> [T]` | Retains elements matching `predicate` in order. |
| `compactMap` | `func compactMap<U>(_ transform: (T) -> U?) -> [U]` | Maps and keeps only non-`nil` results. |
| `flatMap` | `func flatMap<U>(_ transform: (T) -> [U]) -> [U]` | Maps each element to an array and concatenates results. |
| `reduce` | `func reduce<Acc>(_ initial: Acc, _ combine: (Acc, T) -> Acc) -> Acc` | Left-folds elements starting from `initial`. |
| `enumerated` | `func enumerated() -> [(Int, T)]` | Pairs each element with its zero-based index. |
| `reversed` | `func reversed() -> [T]` | Returns a new array in reverse order. |
| `sorted` | `func sorted() -> [T]` | Returns a sorted array (requires `T: Comparable`). |
| `sorted` | `func sorted(by areInIncreasingOrder: (T, T) -> Bool) -> [T]` | Sorts using a custom strict weak ordering predicate. |
| `sorted` | `func sorted<K: Comparable>(byKey key: (T) -> K) -> [T]` | Sorts by the key of each element. Calls `key` once per element, in index order. |
| `min`, `max` | `func min() -> T?` | Smallest or largest element, or `nil` if empty (requires `T: Comparable`). |
| `sum` | `func sum() -> T` | Adds all elements, starting from `T.zero()` (requires `T: Zero`). |
| `join` | `func join(_ separator: String) -> String` | Joins `[String]` elements separated by `separator`. |

Positions are zero-based. The `in:` argument is half-open. An empty,
negative, inverted or out-of-bounds range yields `nil` without invoking
the predicate. Each search stops at the first hit in its direction and
calls its predicate at most once per visited element. When the element
type is optional, finding `nil` yields `.some(nil)`. A miss yields `nil`.

Counted operations clamp the request into `0...count`. A split returns
`nil` if the element is absent and may produce an empty side. Sorting is
stable, so equivalent keys stay in their original order. `min` and `max`
return the first of several equal elements. `join` inserts
the separator only between items and returns `""` for an empty array.

```finch
let bytes: [UInt8] = [65, 47, 66, 47]
assert(bytes.firstIndex(of: 47) == .some(1))
assert(bytes.lastIndex(of: 47, in: 0..<3) == .some(1))
assert(bytes.lastIndex(where: { b in b > 64 }) == .some(2))
assert(bytes.suffix(2) == [66, 47])
assert(bytes.dropLast() == [65, 47, 66])
assert(bytes.splitLast(separator: 47) == .some(([65, 47, 66], [])))
```

**Reject** a search predicate returning an `Int`. The callback must
return `Bool`, for example `{ value in value > 0 }`.

```finch,compile_fail
let values = [1, 2, 3]
let _ = values.firstIndex(where: { value in value })
```

### Parallel Operations & Streaming Bridges

| Method | Signature | Safe in `onExit` | Description |
| :--- | :--- | :---: | :--- |
| `parMap` | `func parMap<U: Send>(limit: Int = 0, _ transform: (T) -> U) -> [U]` | No (spawns) | Runs `transform` concurrently across green threads (bounded by `limit` when `limit > 0`). Requires `T: Send` and shareable captures; results are collected in **completion order**. |
| `parMapOrdered` | `func parMapOrdered<U: Send>(limit: Int = 0, _ transform: (T) -> U) -> [U]` | No (spawns) | Runs `transform` concurrently and returns results in **exact input order**. Requires `T: Send` and shareable captures. |
| `parReduce` | `func parReduce<Acc: Send>(limit: Int = 0, identity: () -> Acc, fold: (Acc, T) -> Acc, merge: (Acc, Acc) -> Acc) -> Acc` | No (spawns) | Folds elements concurrently into partition accumulators created by `identity()`, then combines them with `merge`. Requires `T: Send` and shareable captures. |
| `parEach` | `func parEach(limit: Int = 0, _ body: (T) -> Void)` | No (spawns) | Runs `body` concurrently for every element, draining all workers before returning. Requires `T: Send` and shareable captures. |
| `stream` | `func stream() -> Stream<T>` | **Yes** | Lazily wraps the array as a [`Stream<T>`](streams.md#creating-streams-with-stream) without spawning a task. |
| `iter` | `func iter() -> Iter` | Yes | Opens an independent cursor over a snapshot of the array. |
| `cursor` | `func cursor(in scope: Scope) -> Iter` | Yes | Opens an array cursor in the supplied scope. |
| `buffer` | `func buffer(capacity: Int) -> Stream<T>` | No (spawns) | Wraps the array as a bounded buffered [`Stream<T>`](streams.md#buffering-and-backpressure). Requires `T: Send`. |
| `latest` | `func latest() -> Stream<T>` | No (spawns) | Wraps the array as a latest-snapshot [`Stream<T>`](streams.md#buffering-and-backpressure). Requires `T: Send`. |

```finch
let scores = [12, 5, 29, 8]
let top = scores
    .filter { n in n >= 10 }
    .sorted()
    .map { n in n * 2 }
assert(top == [24, 58])

let doubled = scores.parMap(limit: 4) { n in n * 2 }
assert(doubled.count == 4)

let ordered = scores.parMapOrdered(limit: 4) { n in n + 1 }
assert(ordered == [13, 6, 30, 9])

let sum = scores.parReduce(
    limit: 2,
    identity: { 0 },
    fold: { acc, n in acc + n },
    merge: { a, b in a + b }
)
assert(sum == 54)
assert(scores.stream().toArray() == scores)
```

---

## `Dictionary<K, V>` / `Map<K, V>` (`[K: V]`)

Copy-on-write hash map with `Hashable` keys. `Map<K, V>` is a prelude `typealias` for `Dictionary<K, V>`.

- **Construction**: `["ada": 1, "grace": 2]`, empty literal `[:]`, or `Map<String, Int>()` / `Dictionary<String, Int>()`.
- **`Send`**: `Send` when `K: Send` and `V: Send`.
- **Traits**: `Sequence` and `Iterable` (yields `(K, V)` unordered), conditionally `Equatable` and `Debug` when `K` and `V` conform, and conditionally `Encode`/`Decode` when `K == String` and `V` conforms.

### Subscript Lookup & `[K: V?]` Distinction

Reading `dict[key]` returns `V?`:

- For `[String: Int]`, a missing key returns `nil` and a present key returns `.some(value)`.
- For `[String: Int?]` (optional values), `dict[key]` returns `Int??`:
  - `.none` means **the key is absent**.
  - `.some(nil)` means **the key is present and mapped to `nil`**.
  - `.some(.some(42))` means **the key is present and mapped to `42`**.
- Writing `dict[key] = value` expects `V` (never `V?` as a deletion sentinel). Use `dict.removing(key)` to delete an entry.

### Properties & Methods

| Member | Signature | Description |
| :--- | :--- | :--- |
| `count` | `var count: Int` | Number of key-value entries. |
| `isEmpty` | `var isEmpty: Bool` | `true` when `count == 0`. |
| `containsKey` | `func containsKey(_ key: K) -> Bool` | `true` if `key` exists in the map. |
| `get` | `func get(_ key: K, default fallback: V) -> V` | Returns the stored value for `key`, or `fallback` if absent. |
| `inserting` | `func inserting(_ value: V, forKey key: K) -> [K: V]` | Returns a map with `key` mapped to `value`. |
| `removing` | `func removing(_ key: K) -> [K: V]` | Returns a map without `key`. |
| `merging` | `func merging(_ other: [K: V]) -> [K: V]` | Returns a map combining entries, with `other` overwriting duplicate keys. |
| `merging` | `func merging(_ other: [K: V], _ combine: (V, V) -> V) -> [K: V]` | The same, but `combine(old, new)` gives the value of a key in both. |
| `mapValues` | `func mapValues<U>(_ transform: (V) -> U) -> [K: U]` | Transforms every value while keeping keys intact. |
| `filter` | `func filter(_ predicate: (K, V) -> Bool) -> [K: V]` | Retains entries satisfying `predicate`. |
| `keys` | `func keys() -> [K]` | Returns all keys in an array (unordered). |
| `values` | `func values() -> [V]` | Returns all values in an array (unordered). |

```finch
var counts: Map<String, Int> = ["a": 1, "b": 2]
counts = counts.inserting(3, forKey: "c")
assert(counts.get("missing", default: 0) == 0)
let doubled = counts.mapValues { n in n * 2 }
assert(doubled["b"] == .some(4))

let more = counts.merging(["a": 10, "d": 1]) { old, new in old + new }
assert(more == ["a": 11, "b": 2, "c": 3, "d": 1])
```

`merging` calls the closure once for each key in both dictionaries, in no
fixed order, on the calling task. The value of the receiver comes first. All
calls finish before the dictionary changes, so a task stopped in one of them
leaves the old dictionary in place. The dictionary still holds the old value
during the call. A closure that extends a long list therefore copies it. For
such values assign each entry in a loop, as in
`lists[key] = (lists[key] ?? []) + new`.

---

## `Set<T>`

Unordered copy-on-write hash set of unique `Hashable` elements.

- **Construction**: `#{1, 2, 2, 3}`, and `#{}` where the type is known or `Set<Int>()` for an empty one. `Set.from(_:)` makes a set of an existing array. `Set(...)` with arguments is `E0236`. `[1, 2]` and `[]` work too where a set is expected. An empty set can be [the default of a struct field](../structs-and-classes.md#defaults-of-struct-fields).
- **`Send`**: `Send` when `T: Send`.
- **Traits**: `Sequence` and `Iterable` (yields `T` unordered), conditionally `Equatable`, `Hashable`, `Debug` when `T` conforms.

### Properties & Methods

| Member | Signature | Description |
| :--- | :--- | :--- |
| `count` | `var count: Int` | Number of unique elements. |
| `isEmpty` | `var isEmpty: Bool` | `true` when `count == 0`. |
| `contains` | `func contains(_ value: T) -> Bool` | O(1) average membership test. |
| `inserting` | `func inserting(_ value: T) -> Set<T>` | Returns a set containing `value`. |
| `removing` | `func removing(_ value: T) -> Set<T>` | Returns a set without `value`. |
| `filter` | `func filter(_ predicate: (T) -> Bool) -> Set<T>` | Elements that satisfy `predicate`. |
| `union` | `func union(_ other: Set<T>) -> Set<T>` | Elements in `self` or `other`. |
| `intersection` | `func intersection(_ other: Set<T>) -> Set<T>` | Elements in both `self` and `other`. |
| `subtracting` | `func subtracting(_ other: Set<T>) -> Set<T>` | Elements in `self` not in `other`. |
| `symmetricDifference` | `func symmetricDifference(_ other: Set<T>) -> Set<T>` | Elements in exactly one of `self` or `other`. |
| `isSubset` | `func isSubset(of other: Set<T>) -> Bool` | `true` if every element of `self` is in `other`. |
| `isSuperset` | `func isSuperset(of other: Set<T>) -> Bool` | `true` if `self` contains every element of `other`. |
| `isDisjoint` | `func isDisjoint(with other: Set<T>) -> Bool` | `true` if `self` and `other` share no elements. |
| `stream` | `func stream() -> Stream<T>` | Lazily wraps the set as a [`Stream<T>`](streams.md#creating-streams-with-stream) (unordered, exit-safe). |
| `toArray` | `func toArray() -> [T]` | Copies elements into an array (unordered). |

---

## Sequence Algorithms & Additional Containers (`import collections`)

Use `deduped` to list birds in the order you first saw them. Use
`frequencies` to count all sightings of each species.

```finch
import collections

func main() {
    let birds = ["wren", "finch", "wren"]
    precondition(collections.deduped(birds) == ["wren", "finch"])
    let counts = collections.frequencies(birds)
    precondition(counts["wren"] == .some(2))
}
```

### Traits of a Collection

Every collection implements the traits behind its brackets and literals, so a
function can take any of them, and [your own type can replace a native
one](../traits-and-generics.md#brackets-and-literals).

| Trait | Implemented by | Asks for | Gives |
| --- | --- | --- | --- |
| `Lookup` | `[K: V]` | `get(_:)` | `x[key]`, `containsKey(_:)`, `get(_:default:)` |
| `Keyed: Lookup` | `[K: V]` | `updating(_:_:)`, `removing(_:)` | `x[key] = v`, `inserting(_:forKey:)`, `merging` |
| `Indexed: Container` | `[T]` | `item(at:)`, `updating(at:_:)` | `x[i]`, `x[i] = v`, `replacing(at:with:)`, `get(_:)`, `first`, `last` |
| `ListLiteral` | `[T]`, `Set<T>` | `static func from(items:)` | `[a, b]` |
| `KeyedLiteral` | `[K: V]` | `static func from(entries:)` | `[a: b]` |

```finch
import collections

/// Adds a visit, whatever keeps the counts.
func visiting<C: Keyed>(_ counts: C, _ key: C.Key) -> C where C.Value == Int {
    var counts = counts
    counts[key] = (counts[key] ?? 0) + 1
    return counts
}

func main() {
    let once = visiting(["wren": 1], "finch")
    precondition(visiting(once, "wren") == ["wren": 2, "finch": 1])
}
```

### Collection Algorithms

| Function | Signature | Description |
| :--- | :--- | :--- |
| `count` | `pub func count<S: Iterable>(_ items: S, where matches: (S.Item) -> Bool) -> Int` | Visit each element once and count matches without allocating an intermediate array. |
| `chunked` | `pub func chunked<T>(_ items: [T], size: Int) -> [[T]]` | Splits `items` into contiguous sub-arrays of length `size` (final chunk may be shorter). |
| `windowed` | `pub func windowed<T>(_ items: [T], size: Int) -> [[T]]` | Sliding windows of length `size` across `items`. |
| `partitioned` | `pub func partitioned<T>(_ items: [T], by predicate: (T) -> Bool) -> ([T], [T])` | Splits `items` into `(matching, nonMatching)` preserving relative order. |
| `deduped` | `pub func deduped<T: Equatable>(_ items: [T]) -> [T]` | Removes duplicate elements while preserving first-seen order. |
| `zipArrays` | `pub func zipArrays<A, B>(_ lhs: [A], _ rhs: [B]) -> [(A, B)]` | Pairs elements from `lhs` and `rhs` up to the shorter length. |
| `binarySearch` | `pub func binarySearch<T: Comparable>(_ sorted: [T], target: T) -> Int?` | Binary searches an ascending array, returning the matching index or `nil`. |
| `binarySearch` | `pub func binarySearch<T>(_ sorted: [T], target: T, by compare: (T, T) -> Ordering) -> Int?` | Generic binary search using a caller-supplied comparator returning `Ordering`. |
| `groupBy` | `pub func groupBy<T, K: Hashable>(_ items: [T], key: (T) -> K) -> Map<K, [T]>` | Calls `key` once per item in input order. Each bucket keeps that order, including duplicates. |
| `invertMap` | `pub func invertMap<K: Hashable, V: Hashable>(_ map: Map<K, V>) -> Map<V, [K]>` | Inverts a map, collecting all keys that share each value into `[K]`, in no particular order. |
| `frequencies` | `pub func frequencies<T: Hashable>(_ items: [T]) -> Map<T, Int>` | Counts occurrences of each unique element in `items`. |

Count statuses across an array or a stream with the same predicate.
Counting consumes the rest of an existing iterator.

```finch
import collections

let statuses = [200, 404, 503, 200]
precondition(collections.count(statuses, where: { code in code >= 400 }) == 2)
let iter = statuses.iter()
let _ = iter.next()
precondition(collections.count(iter, where: { code in code == 200 }) == 1)
precondition(iter.next() == nil)
```

## Which collection

Start with `[T]`, `[K: V]` and `Set<T>`. The types below are for what those do
badly. All of them are structs. A copy is independent, and it costs nothing
until one of the two changes.

| You need | Use |
| :--- | :--- |
| Items by position | `[T]` |
| To add at the end and take from the end, as a stack | `[T]` with `appending`, `last` and `removingLast` |
| To take from the front, as a queue, or to keep the last few items | [`Deque<T>`](#deque) |
| Values by key | `[K: V]` |
| A value for a key that is missing, as in a counter or a group | [`DefaultDict<K, V>`](#defaultdict) |
| Keys in the order in which you added them | [`OrderedDict<K, V>`](#ordereddict-and-orderedset) |
| Each item once | `Set<T>`, or [`OrderedSet<T>`](#ordereddict-and-orderedset) to keep the order |
| The smallest item next | [`PriorityQueue<T>`](#priorityqueue) |

**Only the written type changes.** `Deque` can stand where an array stands now,
`OrderedDict` where a dictionary stands and `OrderedSet` where a set stands.
Brackets, literals, `+=` and loops keep working, and each has every method of
the native type:

```finch
import collections

func main() {
    var rooms: OrderedDict<String, [Int]> = ["hall": [1]]   // was [String: [Int]]
    rooms["attic"] = []
    rooms["hall"] = (rooms["hall"] ?? []) + [2]
    precondition(rooms["hall"] == .some([1, 2]) && rooms.keys() == ["hall", "attic"])

    var waiting: Deque<Int> = [1, 2]                        // was [Int]
    waiting += [3]
    waiting[0] = 9
    precondition(waiting == [9, 2, 3])
}
```

Two things differ. The default of a struct field or a parameter is a constant,
so write `OrderedDict()` and `Deque()` [there](../traits-and-generics.md#brackets-and-literals)
and not `[:]` or `[]`. And two collections with an order are equal only in the
same order.

A change such as `line = line.appending(x)` updates the storage in place. This
holds for a variable, an array element, a dictionary entry, a field of a class
or an actor, and in a `Mutex`. In a field and under a lock, a closure for
`updating` has to be [quiet](../strings-and-collections.md#when-a-field-keeps-its-value):
it does not wait and does not look at the same field.

### Deque

A list that is quick at both ends. An array moves all its items when the first
one goes.

```finch
import collections

func main() {
    var recent: Deque<String> = []
    for line in ["one", "two", "three", "four"] {
        recent = recent.appending(line)
        if recent.count > 3 { recent = recent.removingFirst() }
    }
    precondition(recent.toArray() == ["two", "three", "four"])
    precondition(recent.first == .some("two") && recent[2] == "four")
}
```

It has the methods of arrays, and these are its own or differ:

| Member | Description |
| :--- | :--- |
| `[1, 2]`, `Deque<T>()`, `Deque<T>.from(items:)` | A literal where the type is written, an empty deque, or one with the items of an array. |
| `prepending(_:)` | Adds an item at the front. |
| `removingFirst()`, `removingLast()` | An empty deque stays empty, as an array does. |
| `dropFirst(_:)`, `dropLast(_:)`, `prefix(_:)`, `suffix(_:)`, `slice(_:)` | Remove in place too. Leaving out one item of a million costs as much as leaving out one of ten. |
| `line[i]`, `get(_:)` | The item at an index. The brackets trap if there is none, and `get` gives `nil`. |
| `line[i] = x`, `updating(at:_:)` | Replaces an item, or makes it from the old one with a closure. |
| `inserting(_:at:)`, `removing(at:)` | Move the items on the shorter side. |
| `appending(contentsOf:)` | Takes any [`Container`](#what-every-collection-can-do), so also another deque. For two deques there is `a + b`. |

Methods with the same items as a result, such as `filter`, `sorted` and
`prefix`, give a deque. Those with new items, such as `map`, give an array.

To pass items between tasks, use a [stream](streams.md) or a
[`sync.BoundedQueue`](sync.md).

### DefaultDict

A dictionary with a value for every key that is missing. A counter starts at 0
and a group with an empty list. You say so once.

```finch
import collections

func main() {
    var seen = collections.DefaultDict<String, Int>(fallback: 0)
    for bird in ["wren", "owl", "wren"] {
        seen = seen.updating(bird) { n in n + 1 }
    }
    precondition(seen.value(for: "wren") == 2)
    precondition(seen.value(for: "finch") == 0)
    precondition(seen.count == 2)

    var rooms = collections.DefaultDict<String, [Int]>(fallback: [])
    rooms = rooms.updating("hall") { guests in guests + [7] }
    precondition(rooms.entries() == ["hall": [7]])
}
```

**Reading never adds an entry.** `value(for:)` gives the default and leaves the
dictionary alone. `seen[key]` and `get(_:)` give `nil` for a missing key, as for
a dictionary, and `containsKey` tells whether it is there. Loops, `count` and `entries()` have only the stored
entries. `entries()` is a plain dictionary, for example for JSON.

The default is one value and not a function. With a class instance as the
default, every missing key gives the same object. Use
`rooms[name] = Room()` for those.

Two are equal if their entries and their defaults are equal. `mapValues`
changes the default too. `merging` keeps the default of the receiver.

**Reject** a default of another type:

```finch,compile_fail
import collections

func main() {
    let seen = collections.DefaultDict<String, Int>(fallback: "none")
}
```

### OrderedDict and OrderedSet

They have what `[K: V]` and `Set<T>` have, and `first` and `last`. They
keep the order in which you added the keys, in every build and in JSON.

```finch
import collections
import json

func main() {
    var fields: OrderedDict<String, Int> = ["wren": 3, "owl": 1]
    fields["wren"] = 5
    precondition(fields.keys() == ["wren", "owl"])
    precondition(json.encode(fields) == .ok(#"{"wren":5,"owl":1}"#))
    let read: Result<collections.OrderedDict<String, Int>, JsonError> =
        json.decode(#"{"wren":5,"owl":1}"#)
    precondition(read == .ok(fields))

    let seen: OrderedSet<String> = #{"owl", "wren", "owl"}
    precondition(seen.toArray() == ["owl", "wren"])
}
```

- A new key goes to the end. A known one keeps its place. Remove it and insert
  it again to move it to the end.
- Two are equal only if the order is the same too.
- `union` and `merging` have the items of the first one and then the new ones of
  the second. Like those of `Set`, the operations of an `OrderedSet` take every
  [`Container`](#what-every-collection-can-do) of the same items, also an array.
- `updating(key) { old in ... }` gets the old value or `nil`, and stores the
  result.
- Every operation on one key takes the same time on average, however many
  there are. A removal too.
- Both can be read as well as written. `OrderedDict` needs text keys for that, and
  gets the entries in the order of the text. A key or an item that comes twice
  is an error.

### PriorityQueue

The smallest item is always next. Adding one or taking one takes a few more
steps each time the number of items doubles.

```finch
import collections

func main() {
    var due = collections.PriorityQueue<(Int, String)>()
    due = due.adding((30, "tea")).adding((10, "eggs")).adding((20, "toast"))
    var order: [String] = []
    while let (_, name) = due.first {
        order = order.appending(name)
        due = due.removingFirst()
    }
    precondition(order == ["eggs", "toast", "tea"])
}
```

A literal and `from(items:)` take all items at once, and `toSortedArray()` gives the
items in order. A loop over the queue has no fixed order. Items that compare as
equal come out in no fixed order either. Add a number to them if they need one.

For the largest first, give your type the opposite order in `compare(to:)`.

### What every collection can do

`Container` is the trait for all of these types and for `[T]`, `[K: V]` and
`Set<T>`. A type writes `iter()` and `count`, and gets `isEmpty`, `toArray`,
`contains`, `first(where:)`, `allSatisfy`, `forEach`, `map`, `filter`,
`compactMap` and `reduce`.

```finch
import collections

struct Shelf { let books: [String] = []; let magazines: [String] = []
    var count: Int { self.books.count + self.magazines.count }
}
impl Sequence for Shelf {
    func iter() -> collections.ListCursor<String> {
        return collections.ListCursor(items: self.books + self.magazines)
    }
}
impl collections.Container for Shelf {}

func longest<C: collections.Container>(_ names: C) -> Int where C.Item == String {
    return names.reduce(0) { best, name in best.max(name.count) }
}

func main() {
    let shelf = Shelf(books: ["Birds"], magazines: ["Bridges"])
    precondition(!shelf.isEmpty && shelf.contains("Birds"))
    precondition(longest(shelf) == 7 && longest(["owl"]) == 3)
}
```

`count` has to stand in the struct, because an `impl` block holds no
properties. Ask for `Container` if a function needs the number of items or reads
them twice. For one loop `Iterable` is enough, and it also takes a stream.

Every method of `[T]`, `[K: V]` and `Set<T>` with one of these three as its argument
also takes any other `Container` of the same items, such as `list.appending(contentsOf:
line)` for a deque or `set.union(list)`. So does `Set.from(_:)`. The method makes an
array of the items first. An argument of the native type goes in as it is.

```finch
import collections

func main() {
    let line: collections.Deque<Int> = [3, 4]
    precondition([1, 2].appending(contentsOf: line) == [1, 2, 3, 4])
    let ages: collections.OrderedDict<String, Int> = ["Ada": 36]
    precondition(["Grace": 45].merging(ages)["Ada"] == .some(36))
}
```

All types of this module are ordinary Finch, without help from the compiler. A program
can write its own in the same way.
