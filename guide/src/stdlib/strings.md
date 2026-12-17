# UTF-8 Strings & Text

Finch `String` values are **immutable, copy-on-write, valid UTF-8 byte buffers** with value semantics and explicit Unicode units. There is no implicit integer indexing (`s[0]` is a compile-time error) and no hidden normalization on equality or hashing.

> **Guide:** See [UTF-8 Strings and Copy-on-Write Collections](../strings-and-collections.md) for an introduction to Finch text handling and grapheme iteration.

---

## `String` Semantics

- **Storage**: Copy-on-write UTF-8 buffer (`Send`, `Equatable`, `Hashable`, `Comparable`, `Display`, `Debug`, `Default`, `Encode`, `Decode`, `Iterable`).
- **Equality & Hashing (`==`, `Hashable`)**: Compares and hashes **exact UTF-8 bytes**. Composed `"caf\u{00E9}"` and decomposed `"cafe\u{0301}"` are **not** equal until explicitly normalized with `.normalized(.nfc)`.
- **Ordering (`<`, `Comparable`)**: Lexicographic UTF-8 byte order.
- **Iteration (`for ch in text`)**: Iterates by **extended grapheme cluster**, yielding one `String` per cluster (for example, `"👩🏽‍💻"` is one cluster).
- **No integer subscript**: `text[i]` is rejected by the compiler. Use `text.utf8`, `text.scalars`, `text.slice(utf8:)`, or grapheme iteration instead.

---

## Properties & Views

| Property | Type | Meaning |
| :--- | :--- | :--- |
| `count` | `Int` | Number of extended grapheme clusters in `self`. |
| `isEmpty` | `Bool` | `true` when `self` contains zero bytes. |
| `utf8` | `Utf8View` | Zero-copy view over raw UTF-8 bytes (`UInt8`). |
| `scalars` | `ScalarView` | Zero-copy view over Unicode scalar values (`UnicodeScalar`). |

### `Utf8View` and `ScalarView`

Both views are `Send` and `Iterable` (`Utf8View` yields `UInt8`; `ScalarView` yields `UnicodeScalar`):

| Member | Signature | Description |
| :--- | :--- | :--- |
| `count` | `var count: Int` | Byte count (`Utf8View`) or Unicode scalar count (`ScalarView`). |
| `isEmpty` | `var isEmpty: Bool` | `true` when the view has zero units. |
| `toArray` | `func toArray() -> [UInt8]` / `-> [UnicodeScalar]` | Copies the view's elements into an array. |

```finch
let flag = "café"
let bytes = flag.utf8.toArray()       // [UInt8]
let scalarCount = flag.scalars.count  // 4
let clusterCount = flag.count         // 4
```

---

## Normalization (`NormalizationForm`)

```finch
pub enum NormalizationForm {
    case nfc
    case nfd
    case nfkc
    case nfkd
}
```

| Method | Signature | Description |
| :--- | :--- | :--- |
| `normalized` | `func normalized(_ form: NormalizationForm) -> String` | Returns the string normalized to `.nfc`, `.nfd`, `.nfkc`, or `.nfkd`. |

```finch
let composed = "caf\u{00E9}"
let decomposed = "cafe\u{0301}"
assert(composed != decomposed)
assert(composed.normalized(.nfc) == decomposed.normalized(.nfc))
```

---

## `String` Methods

All `String` methods leave the receiver unchanged and return a new `String` (or query result).

### Grapheme Cluster Slicing & Trimming

| Method | Signature | Description |
| :--- | :--- | :--- |
| `prefix` | `func prefix(_ count: Int) -> String` | First `count` extended grapheme clusters (clamped to `0...self.count`). |
| `suffix` | `func suffix(_ count: Int) -> String` | Last `count` extended grapheme clusters (clamped to `0...self.count`). |
| `dropFirst` | `func dropFirst(_ count: Int = 1) -> String` | Drops the first `count` extended grapheme clusters (defaults to `1`). |
| `dropLast` | `func dropLast(_ count: Int = 1) -> String` | Drops the last `count` extended grapheme clusters (defaults to `1`). |
| `trimmed` | `func trimmed() -> String` | Removes leading and trailing Unicode whitespace. |

### Checked UTF-8 Slicing

| Method | Signature | Description |
| :--- | :--- | :--- |
| `slice` | `func slice(utf8 range: Range<Int>) -> String?` | Extracts the substring for UTF-8 byte range `start..<end`. Returns `nil` if `range` is out of bounds or does not fall on valid UTF-8 scalar boundaries. |
| `byteOffset` | `func byteOffset(of substring: String) -> Int?` | Returns the starting UTF-8 byte offset of the first occurrence of `substring`, or `nil` if not found. |

```finch
let text = "hello, 世界"
if let idx = text.byteOffset(of: "世") {
    let tail = text.slice(utf8: idx..<text.utf8.count)
    assert(tail == .some("世界"))
}
// Slicing into the middle of a multi-byte UTF-8 sequence returns nil:
assert(text.slice(utf8: 7..<8) == nil)
```

### Searching, Splitting, Case & Replacement

| Method | Signature | Description |
| :--- | :--- | :--- |
| `contains` | `func contains(_ substring: String) -> Bool` | `true` if `substring` occurs as an exact UTF-8 byte sequence inside `self`. |
| `hasPrefix` | `func hasPrefix(_ prefix: String) -> Bool` | `true` if `self` begins with `prefix` (exact UTF-8 bytes). |
| `hasSuffix` | `func hasSuffix(_ suffix: String) -> Bool` | `true` if `self` ends with `suffix` (exact UTF-8 bytes). |
| `replacing` | `func replacing(_ target: String, with replacement: String) -> String` | Replaces every non-overlapping occurrence of `target` with `replacement`. |
| `split` | `func split(separator: String) -> [String]` | Splits `self` around every occurrence of `separator`. |
| `lines` | `func lines() -> [String]` | Splits `self` into lines (handling `\n` and `\r\n`). |
| `lowercased` | `func lowercased() -> String` | Returns the Unicode-lowercased copy of `self`. |
| `uppercased` | `func uppercased() -> String` | Returns the Unicode-uppercased copy of `self`. |
| `repeating` | `func repeating(_ count: Int) -> String` | Repeats `self` `count` times (`""` if `count <= 0`). |

> **Joining strings**: To join `[String]` back into one string, use [`Array.join(_:)`](collections.md#arrayt-t): `["a", "b", "c"].join(", ")` yields `"a, b, c"`.

---

## Integer Parsing, Formatting & Text Utilities (`import strings`)

```finch
import strings
```

The `strings` module extends `String` with checked integer parsing/formatting, padding, prefix/suffix stripping, and text utilities.

### `ParseIntError`

```finch
pub enum ParseIntError: Equatable, Debug {
    case empty
    case invalidDigit(String)
    case invalidRadix(Int)
    case overflow
}
```

- **`Send`**: Derived `Send`.

### Functions

| Function | Signature | Description |
| :--- | :--- | :--- |
| `parseInt` | `pub func parseInt(_ text: String) -> Result<Int, ParseIntError>` | Parses a base-10 signed integer with overflow checking. |
| `parseInt` | `pub func parseInt(_ text: String, radix: Int) -> Result<Int, ParseIntError>` | Parses a signed integer in base `radix` (`2...36`). Returns `.err(.invalidRadix(radix))` outside `2...36`. |
| `formatInt` | `pub func formatInt(_ value: Int, radix: Int) -> String` | Formats `value` in base `radix` (`2...36`). |
| `padLeft` | `pub func padLeft(_ text: String, toLength width: Int, with pad: String) -> String` | Left-pads `text` with `pad` until `count >= width`. |
| `padRight` | `pub func padRight(_ text: String, toLength width: Int, with pad: String) -> String` | Right-pads `text` with `pad` until `count >= width`. |
| `trimPrefix` | `pub func trimPrefix(_ text: String, prefix: String) -> String` | Removes a single leading `prefix` if present; otherwise returns `text`. |
| `trimSuffix` | `pub func trimSuffix(_ text: String, suffix: String) -> String` | Removes a single trailing `suffix` if present; otherwise returns `text`. |
| `splitOnce` | `pub func splitOnce(_ text: String, separator: String) -> (String, String)?` | Splits `text` on the first occurrence of `separator`, returning `(before, after)` or `nil`. |
| `lines` | `pub func lines(_ text: String) -> [String]` | Splits `text` into lines. |
| `words` | `pub func words(_ text: String) -> [String]` | Splits `text` on whitespace, omitting empty segments. |
| `repeatString` | `pub func repeatString(_ text: String, count: Int) -> String` | Repeats `text` `count` times. |
| `commonPrefix` | `pub func commonPrefix(_ lhs: String, _ rhs: String) -> String` | Returns the longest shared extended grapheme cluster prefix of `lhs` and `rhs`. |
| `isAscii` | `pub func isAscii(_ text: String) -> Bool` | `true` if every UTF-8 byte is `< 128`. |
| `isAsciiDigits` | `pub func isAsciiDigits(_ text: String) -> Bool` | `true` if `text` is non-empty and consists exclusively of ASCII `'0'...'9'`. |
| `countOccurrences` | `pub func countOccurrences(_ text: String, of needle: String) -> Int` | Counts non-overlapping occurrences of `needle` in `text`. |
| `reverseClusters` | `pub func reverseClusters(_ text: String) -> String` | Reverses `text` by extended grapheme cluster without splitting multi-scalar emojis. |

```finch
import strings

# func demo() -> Result<Int, ParseIntError> {
let n = parseInt("ff", radix: 16)?       // 255
let padded = padLeft("42", toLength: 5, with: "0")  // "00042"
let stripped = trimPrefix("https://finch.dev", prefix: "https://")
assert(stripped == "finch.dev")
# let _ = padded
# return .ok(n)
# }
```
