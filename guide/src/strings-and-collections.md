# UTF-8 Strings and Copy-on-Write Collections

Strings, arrays, dictionaries, and sets in Finch are all **value types** backed by copy-on-write (CoW) storage. Assigning or passing a collection is O(1); the underlying buffer is only copied if you update a collection that is shared with another binding.

## UTF-8 strings

Every Finch `String` is guaranteed to hold valid UTF-8 bytes.

### Literals, interpolation, and raw strings

```finch
let name = "Finch"
let greeting = "Hello, \(name)! 2 + 2 = \(2 + 2)"

// Raw strings ignore backslashes unless preceded by `#`
let regex = #"^\d{4}-\d{2}-\d{2}$"#
let rawInterp = #"path=\#(name)\data"#

// Multiline strings strip common leading indentation matching the closing `"""`
let banner = """
    Line 1
    Line 2
    """
```

### Exact byte equality and explicit normalization

Finch compares and hashes strings by **exact UTF-8 bytes**. That keeps `==` and dictionary lookups fast and predictable across platforms:

```finch
let composed = "\u{E9}"      // U+00E9 ("é")
let decomposed = "e\u{301}"  // "e" + U+0301 combining acute accent

assert(composed != decomposed)
assert(composed.normalized(.nfc) == decomposed.normalized(.nfc))
```

When comparing user-entered text where canonical Unicode equivalence matters, normalize explicitly with `.normalized(.nfc)`.

### Grapheme clusters, scalars, and UTF-8 bytes

Unicode text has three useful views, and Finch makes each one explicit:

- **Extended grapheme clusters (default):** `for ch in text` yields each user-perceived character as a `String`. `text.count`, `text.prefix(_:)`, `text.suffix(_:)`, `text.dropFirst(_:)`, and `text.dropLast(_:)` all count extended grapheme clusters.
- **Unicode scalars:** `text.scalars` (e.g. `text.scalars.count`).
- **UTF-8 bytes:** `text.utf8` (e.g. `text.utf8.count`).

```finch
let text = "e\u{301}👩🏽‍💻"

print("clusters=\(text.count)")         // 2
print("scalars=\(text.scalars.count)")  // 6
print("bytes=\(text.utf8.count)")       // 16

for ch in text {
    print(ch) // prints "é" then "👩🏽‍💻"
}
```

### No integer indexing — use checked `slice(utf8:)`

Integer indexing (`text[0]`) is **rejected at compile time** because indexing into UTF-8 by integer offset is either slow (O(n) for graphemes) or unsafe (splitting multi-byte sequences).

Instead, locate byte boundaries with `byteOffset(of:)` and extract substrings safely with `slice(utf8:)`, which returns `String?` (`nil` if a bound falls out of range or inside a UTF-8 code point):

```finch
let word = "e\u{301}" // 3 UTF-8 bytes: 'e' (1 byte) + U+0301 (2 bytes)

let ok = word.slice(utf8: 0..<1)      // .some("e")
let bad = word.slice(utf8: 0..<2)     // nil (splits combining accent!)

let line = "key=value"
if let eq = line.byteOffset(of: "=") {
    let key = line.slice(utf8: 0..<eq) ?? ""
    print(key) // "key"
}
```

Common `String` methods include `isEmpty`, `hasPrefix(_:)`, `hasSuffix(_:)`, `contains(_:)`, `trimmed()`, `lowercased()`, `uppercased()`, `replacing(_:with:)`, `split(separator:)`, `lines()`, and `repeating(_:)`.

## Arrays (`Array<T>` / `[T]`)

Arrays preserve element index order and support `[T]` shorthand syntax:

```finch
let nums = [5, 1, 4, 2, 3]
let first = nums[0]          // 5
let length = nums.count      // 5
```

Because `Array` is a value type with immutable receivers, structural updates return a new array (sharing or reusing the buffer via copy-on-write):

```finch
var tags = ["api", "v1"]
let snapshot = tags                 // O(1) value copy
tags = tags.appending("stable")     // `snapshot` still has ["api", "v1"]

assert(snapshot.count == 2)
assert(tags.count == 3)
```

### Transforming and querying arrays

```finch
let nums = [5, 1, 4, 2, 3]

let doubled = nums.map { n in n * 2 }
let evens = nums.filter { n in n % 2 == 0 }
let big = nums.compactMap { n in
    if n > 2 { return .some(n * 10) }
    return nil
}
let sum = nums.reduce(0) { acc, n in acc + n }
let sorted = nums.sorted()
let descending = nums.sorted(by: { a, b in a > b })

let csv = nums.map { n in "\(n)" }.join(", ")

assert(csv == "5, 1, 4, 2, 3")
assert(nums.contains(4))
assert(nums.contains(where: { n in n > 4 }))
assert(nums.allSatisfy { n in n > 0 })
```

Other value-returning array methods include `appending(contentsOf:)`, `inserting(_:at:)`, `removing(at:)`, `replacing(at:with:)`, `reversed()`, `flatMap`, `first(where:)`, and `join(_:)` (on `[String]`; prefer `.map { ... }.join(...)` or `fmt.joinMapped` over manual index loops). For bounded parallel mapping across green threads, see [collection parallelism](green-threads.md#collection-parallelism-parmap-parmapordered-and-parreduce).

## Dictionaries (`Dictionary<K, V>` / `Map<K, V>` / `[K: V]`)

A dictionary maps `Hashable` keys to values. `Map<K, V>` is a standard library `typealias` for `Dictionary<K, V>`, and `[K: V]` is the shorthand type syntax (`[:]` for an empty dictionary):

```finch
let limits: Map<String, Int> = ["local": 4, "remote": 8]
let updated = limits.inserting(16, forKey: "batch")

assert(limits.count == 2)
assert(updated.get("batch", default: 0) == 16)
assert(updated.containsKey("remote"))

let trimmed = updated.removing("local")
```

You can also assign through subscript syntax on a `var` dictionary:

```finch
var counts: [String: Int] = [:]
counts["hits"] = 1
counts["hits"] = 2
```

### Distinguishing `nil` values from absent keys (`[K: V?]`)

When a dictionary's value type is itself optional (`[String: Int?]`), subscript lookup returns `Int??`:

- `.none` — the key is **not in the dictionary**.
- `.some(.none)` (equivalently `.some(nil)`) — the key **is present**, and its stored value is `nil`.
- `.some(.some(v))` — the key is present with value `v`.

```finch
var scores: [String: Int?] = [:]
scores["Ada"] = .some(42)
scores["Ada"] = nil          // stores nil under "Ada" (does NOT delete the key)

match scores["Ada"] {
    case let .some(.some(v)) => print("score: \(v)")
    case .some(.none) => print("present, cleared")
    case .none => print("absent")
}

scores = scores.removing("Ada") // now scores["Ada"] is `.none`
```

Notice that assigning `nil` updates the stored optional value rather than silently deleting the entry; use `.removing(_:)` to remove a key explicitly.

## Sets (`Set<T>`)

`Set<T>` stores unique `Hashable` elements with value-returning set algebra operations:

```finch
let left = Set.from([1, 2, 3])
let right = Set.from([3, 4, 5])

let combined = left.union(right)                // {1, 2, 3, 4, 5}
let common = left.intersection(right)           // {3}
let onlyLeft = left.subtracting(right)          // {1, 2}
let exclusive = left.symmetricDifference(right) // {1, 2, 4, 5}

assert(common.isSubset(of: left))
assert(left.contains(2))
```

## Make ordering explicit

Finch follows a clear ordering contract across collections:

- **`Array` preserves index order.** Iteration visits elements from `0` to `count - 1`.
- **`Dictionary` / `Map` and `Set` iteration is unordered.** Never rely on hash iteration order for deterministic output, tests, or wire formats. Whenever you need a deterministic order, convert and sort explicitly — for example, `set.toArray().sorted()` or `dict.keys().sorted()`.

For complete method tables, integer parsing and text utilities (`import strings`), and additional algorithms and containers (`Queue`, `Stack`, `Counter`, `MultiMap` via `import collections`), see [UTF-8 Strings & Text](stdlib/strings.md) and [Collections & Containers](stdlib/collections.md).

Next, learn how to write reusable abstractions over types in [Traits, Generics, and Existentials](traits-and-generics.md).
