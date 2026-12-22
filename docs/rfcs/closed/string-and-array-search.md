# RFC — Finding, slicing and transforming strings and arrays

**Status** — Implemented. See [array searches](../../../guide/src/stdlib/collections.md#searching-transforming--sorting),
[UTF-8 offsets](../../../guide/src/stdlib/strings.md#checked-utf-8-slicing) and
[cluster transforms](../../../guide/src/stdlib/strings.md#searching-and-transforming-grapheme-clusters).

## Start with a real parser

The [URI parser](../../../stdlib/uri/uri.finch) used to copy the entire
string for each slash, colon, closing bracket or dot. It now uses
the same directional search methods as other code.

Keep the decision about dotfiles in URI. Ask the string
for the last occurrence. No temporary byte array or integer code for
a period.

```finch
func extensionOfName(_ name: String) -> String? {
    guard let dot = name.lastByteOffset(of: ".") else { return nil }
    let end = name.utf8.count
    if dot == 0 || dot + 1 == end { return nil }
    return name.slice(utf8: (dot + 1)..<end)
}

func main() {
    precondition(extensionOfName("café.tar.gz") == .some("gz"))
    precondition(extensionOfName(".config") == nil)
    precondition(extensionOfName("report.") == nil)
}
```

The next example shows why the index unit matters. In `"a/🐦/b"`
the slashes are at byte offsets 1 and 6, or at grapheme positions 1
and 3. A byte offset works directly with `slice(utf8:)`.

## Selecting and ordering values

```finch
func main() {
    let names = ["pear", "fig", "apple"]
    let short = names.filter { name in name.count <= 4 }
    print(short.sorted().join(", "))
    print("a/🐦/b".byteOffset(of: "/") ?? -1)
    print("a/🐦/b".prefix(3))
    print("a/🐦/b".suffix(2))
    print(names.first(where: { name in name.hasPrefix("p") }) ?? "-")
}
```

This prints `fig, pear`, `1`, `a/🐦`, `/b` and `pear`, in order. Reuse
[the array methods](../../../guide/src/stdlib/collections.md) and [the
string methods](../../../guide/src/stdlib/strings.md).

## One name per question

| Question | Array | String |
| --- | --- | --- |
| Find the matching value | `first(where:)` and `last(where:)` | `first(where:)` and `last(where:)` over clusters |
| Find its position | `firstIndex(of:)` and `lastIndex(of:)` | `byteOffset(of:)` and `lastByteOffset(of:)` |
| Match a predicate | `firstIndex(where:)` and `lastIndex(where:)` | Use byte search on `utf8` for ASCII syntax |
| Keep selected elements | `filter` | `filter` returning text |
| Transform elements | `map`, `compactMap`, `flatMap` | `map` returning an array of transformed clusters |
| Sort without changing the input | `sorted()`, `sorted(by:)` | `sorted()` and `sorted(by:)` returning `[String]` |
| Join components | `[String].join(separator)` | `text.split(separator: s).join(s)` when empty fields are preserved |
| Keep or skip ends | `prefix`, `suffix`, `dropFirst` and `dropLast` | Same methods, measured in clusters |
| Test the ends | `hasPrefix` and `hasSuffix` for arrays | Same methods, exact byte comparison |
| Split around one match | `splitOnce(separator:)` and `splitLast(separator:)` | `strings.splitLast` beside `strings.splitOnce` |

“Find” describes a family. `first(where:)` returns the item and
`firstIndex(where:)` returns its position. That distinction is useful
on `[Int]`, where both results have the type `Int?`. Avoid a second
`find` spelling or a mutating `sort` that would suggest in-place
modification of an immutable value. For lazy transforms and generic
iteration use [ranges](ranges.md).

Parse fixed ASCII delimiters on a zero-copy view.
The predicate takes one `UInt8`. A protocol library still chooses
which delimiters count and what escaping means.

```finch
func authorityEnd(_ text: String) -> Int {
    let stop = text.utf8.firstIndex(where: { byte in
        byte == 47 || byte == 63 || byte == 35
    })
    return stop ?? text.utf8.count
}

func main() {
    let bytes: [UInt8] = [65, 47, 66, 47]
    precondition(bytes.firstIndex(of: 47) == .some(1))
    precondition(bytes.lastIndex(of: 47) == .some(3))
    precondition(bytes.suffix(2) == [66, 47])
    precondition(authorityEnd("café.net?q") == 9)
}
```

### Exact contracts

- All positions are zero-based. Return `nil` on a miss. On arrays,
  `of:` and prefix comparisons require `Equatable`. Predicate forms
  require no equality bound. Search in the stated direction, stop at
  the first hit in that direction and never evaluate a predicate twice
  for one item. An empty input calls no predicates.
- Use `firstIndex(of:in:)`, `lastIndex(of:in:)` and their `where:in:`
  variants for ranges of array indices. Reuse those on `Utf8View`.
  Return the **original** index. A negative, inverted or out-of-bounds
  range yields `nil` before reading data. `prefix(n)`, `suffix(n)`,
  `dropFirst(n)` and `dropLast(n)` clamp counts into `0...count`.
  The two drop methods default to one.
- `byteOffset(of:in:)` and `lastByteOffset(of:in:)` on `String` accept
  a half-open range of UTF-8 offsets. Require both endpoints to be
  scalar boundaries. Find only a match contained in the range.
  The empty needle matches the lower bound going forward and the
  upper bound going backward. On `"aaa"` the last `"aa"` starts at 1.
  For repeated nonoverlapping matches advance by the needle length.
  Reject an empty delimiter for split-once operations by returning
  `nil`. A present delimiter can leave either side empty.
- A raw byte search may find a continuation byte. A checked string
  slice through that byte must still fail. Exact substring search
  requires no normalization and can match inside a grapheme cluster.
  Cluster predicates use the original segmentation. `filter` joins
  the kept text in order, so boundaries may change in the result.
  `sorted` returns separate clusters to preserve their identities.
- Add stable sorting as an explicit guarantee. A custom comparator
  supplies a strict weak ordering. Equal keys retain input order.
  For strings the default comparison is bytewise. Locale-sensitive
  collation is outside this change. `join` inserts a separator only
  between elements. Joining no elements returns the empty string.

**Reject** `text[6]`. The diagnostic should point to
`text.utf8.firstIndex(of:)` for byte-oriented work or `first(where:)`
for a character. A predicate returning an integer needs to return
`Bool`. A method returning an optional must distinguish a found
optional element containing `nil` from an absent result.

## Implementation and migration

1. Put forward and reverse scans on a shared indexed collection
   implementation. A one-byte equality search can use a runtime
   primitive where profitable. Closures remain ordinary calls, with
   the same capture and suspension rules as `filter`. Keep the
   receiver alive across calls. No borrowed pointer may survive a
   reallocation. Check reverse-loop termination before decrementing.
2. Extend the [existing string search](../../../crates/finch-rt/src/collections/string.rs)
   with bounded reverse search. Reuse checked slicing and string
   construction. For `filter` and `join`, build the result once.
   Do not split a string into all its clusters to find the first.
3. Migrate [bracketed hosts](../../../stdlib/uri/uri.finch),
   [scheme and authority](../../../stdlib/uri/uri.finch) and
   [filename logic](../../../stdlib/uri/uri.finch). Replace
   manual loops in [HostPort](../../../stdlib/io/path_and_addr.finch)
   and path helpers too. Leave URI percent escaping, default ports,
   dotfile policy and filesystem root behavior in their own modules.
   Searching for `"/"` must not turn the spelling `"%2F"` into a slash.
4. Keep the public spelling close to [Swift’s index search](https://developer.apple.com/documentation/swift/array/firstindex(of:)).
   [Rust str](https://doc.rust-lang.org/std/primitive.str.html#method.rfind)
   also exposes reverse search in byte units. [Kotlin](https://kotlinlang.org/docs/collection-elements.html)
   shows why the first matching value and its index deserve different names.
5. Compare every search to a reference scan for empty, repeated,
   overlapping, first and last matches. Count callback invocations.
   Test embedded NUL, decomposed text, emoji and invalid ranges.
   Run URI, I/O and strings tests and count allocations on a long
   authority with no delimiter. The search itself should allocate
   nothing. See [verification cases](../../kani-regressions.md).
