# UTF-8 Strings & Text

[API reference](../api/index.md) · [`strings`](../api/strings.md) · [`prelude`](../api/prelude.md)

Finch `String` values are **immutable, copy-on-write, valid UTF-8 byte buffers** with value semantics and explicit Unicode units. There is no implicit integer indexing (`s[0]` is a compile-time error) and no hidden normalization on equality or hashing.

> **Guide:** See [UTF-8 Strings and Copy-on-Write Collections](../strings-and-collections.md) for an introduction to Finch text handling and grapheme iteration.

---

## `String` Semantics

- **Storage**: Copy-on-write UTF-8 buffer (`Send`, `Equatable`, `Hashable`, `Comparable`, `Display`, `Debug`, `Encode`, `Decode`, `Iterable`).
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
| `utf16` | `Utf16View` | Lazy view of UTF-16 code units (`UInt16`). |
| `utf32` | `Utf32View` | Lazy view of UTF-32 code units (`UInt32`). |

All four views are shareable sequences. Getting a view takes constant
time. `isEmpty` tests for an empty string. `count` counts the units of
that view without copying the text. It takes constant time for UTF-8
and can scan the string for scalars, UTF-16 and UTF-32. `toArray()`
makes an owned array of the corresponding element type.

```finch
let text = "e\u{301}🐦"
assert(text.count == 2)
assert(text.scalars.count == 3)
assert(text.utf8.count == 7)
assert(text.utf16.count == 4)
assert(text.utf32.count == 3)
assert(String.fromScalars(text.scalars.toArray()) == text)
```

A `UnicodeScalar` always holds a legal code point. Use
`UnicodeScalar.fromInt(n)` to validate one. Negative numbers, values
above `0x10FFFF` and surrogates (`0xD800...0xDFFF`) give `nil`.
`scalar.value()` returns the code point as an `Int`. A `UInt32` from
an external source still needs validation.

## Converting text and bytes

Use `String.fromUtf8(bytes)` for a `String?` or
`String.fromUtf8Lossy(bytes)` for text with each malformed subsequence
replaced by U+FFFD. Neither constructor needs an import. Both preserve
embedded zero bytes, newlines and the original normalization.

Import `strings` for detailed errors and other encodings. `TextEncoding`
has `.utf8`, `.ascii`, `.utf16(Endian)` and `.utf32(Endian)`. Specify
`.little` or `.big` for multi-byte wire units. A byte order mark stays
in the text as U+FEFF when it matches the chosen order. Encoders never
prepend a mark, and decoders never switch byte order automatically.

| Conversion | Result |
| --- | --- |
| `strings.decode(bytes, as: encoding)` | `Result<String, TextError>` |
| `strings.decodeLossy(bytes, as: encoding)` | `String` with U+FFFD replacements |
| `strings.encode(text, as: encoding)` | `Result<[UInt8], TextError>` |
| `strings.decodeUtf16(units)` with `[UInt16]` | `Result<String, TextError>` |
| `strings.decodeUtf32(units)` with `[UInt32]` | `Result<String, TextError>` |

```finch
import strings

func main() -> Result<Void, TextError> {
    let bytes: [UInt8] = [0x3D, 0xD8, 0x26, 0xDC]
    let bird = strings.decode(bytes, as: .utf16(.little))?
    assert(bird == "🐦")
    assert(strings.decodeUtf16(bird.utf16.toArray())? == bird)
    assert(strings.encode(bird, as: .utf16(.little))? == bytes)
    assert(strings.encode(bird, as: .ascii).isErr)
    return .ok(())
}
```

**Reject** passing raw bytes to `decodeUtf16`. It expects `[UInt16]`
units. Use `decode(_:as:)` with an explicit byte order as above.

```finch,compile_fail
import strings
let bytes: [UInt8] = [65, 0]
let _ = strings.decodeUtf16(bytes)
```

`TextError` records the `encoding`, a `reason` and a `location` without
retaining the input. Locations give a zero-based start and length.
`.bytes(start, length)` counts input bytes, including the original
string's UTF-8 bytes for an encoding failure. A typed unit input uses
`.utf16Units(start, length)` or `.utf32Units(start, length)`. Reasons
include `.badLead`, `.badContinuation`, `.overlong`, `.surrogate`,
`.outOfRange`, `.unpairedHigh`, `.unpairedLow`, `.incomplete` and
`.nonAscii`. Lossy decoding replaces each maximal malformed subpart,
preserving the next valid unit. ASCII encoding always fails on the
first non-ASCII scalar.

### Incremental decoding

A task-local `TextDecoder` emits complete characters as they arrive
and keeps at most three unfinished bytes. A later combining mark can
extend an earlier grapheme. Call `finish()` once to detect truncation.

```finch
import strings

func main() -> Result<Void, TextError> {
    let decoder = TextDecoder.new(.utf8)
    assert(decoder.push([65, 0xF0, 0x9F])? == "A")
    assert(decoder.push([0x90, 0xA6, 66])? == "🐦B")
    assert(decoder.finish()? == "")
    return .ok(())
}
```

Strict decoding reports the first error at its absolute byte offset
in the stream, with no partial output from the failing call. Earlier
successful calls keep their output. After failure or `finish()`, both
methods return a `.closed` error. `TextDecoder.new(.utf8, mode: .replace)`
gives the same text as `decodeLossy` regardless of chunk boundaries.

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
| `dropFirst` | `func dropFirst(_ count: Int = 1) -> String` | Drops the first `count` clusters. The default is `1`. Negative counts drop nothing. |
| `dropLast` | `func dropLast(_ count: Int = 1) -> String` | Drops the last `count` clusters. The default is `1`. Negative counts drop nothing. |
| `trimmed` | `func trimmed() -> String` | Removes leading and trailing Unicode whitespace. |

### Checked UTF-8 Slicing

| Method | Signature | Description |
| :--- | :--- | :--- |
| `slice` | `func slice(utf8 range: Range<Int>) -> String?` | Extracts the substring for UTF-8 byte range `start..<end`. Returns `nil` if `range` is out of bounds or does not fall on valid UTF-8 scalar boundaries. |
| `byteOffset` | `func byteOffset(of substring: String) -> Int?` | Returns the starting UTF-8 byte offset of the first occurrence of `substring`, or `nil` if not found. |
| `lastByteOffset` | `func lastByteOffset(of substring: String) -> Int?` | Last exact occurrence, including overlaps. |
| `byteOffset`, `lastByteOffset` | `(of: String, in: Range<Int>) -> Int?` | Search a checked half-open byte range. Return the original byte offset. |

Both endpoints must be UTF-8 scalar boundaries. Invalid ranges and
misses yield `nil`. Only matches entirely inside the range count.
An empty needle matches the lower bound going forward and the upper
bound going backward. On `"aaa"` the last `"aa"` starts at byte 1.
A match can start inside a grapheme cluster such as a combining accent.

For protocol bytes, `text.utf8` supports the [array index searches](collections.md#searching-transforming--sorting)
with `UInt8` elements, including the `in:` variants. They can find
a continuation byte, which is still invalid as a slice boundary.

```finch
let text = "hello, 世界"
if let idx = text.byteOffset(of: "世") {
    let tail = text.slice(utf8: idx..<text.utf8.count)
    assert(tail == .some("世界"))
}
// Slicing into the middle of a multi-byte UTF-8 sequence returns nil:
assert(text.slice(utf8: 7..<8) == nil)
```

```finch
let name = "a/🐦/b"
assert(name.lastByteOffset(of: "/") == .some(6))
assert(name.byteOffset(of: "/", in: 2..<8) == .some(6))
assert(name.utf8.firstIndex(of: 0x9F) == .some(3))
assert(name.slice(utf8: 0..<3) == nil)
```

**Reject** `name[6]` because the intended unit is ambiguous. Use
`name.utf8.firstIndex(of:)` to locate a byte or `name.first(where:)`
to find a character.

```finch,compile_fail
let name = "a/🐦/b"
let _ = name[6]
```

### Searching and transforming grapheme clusters

`first(where:)` and `last(where:)` return the matching cluster as a
`String?`. They stop at the first hit in their direction. Predicates
take a single `String` and return `Bool`. They see the original
segmentation even if kept clusters combine after a `filter`.
`map` returns an array. Stable `sorted()` and `sorted(by:)` also
return arrays to preserve the individual clusters. The default order
uses exact UTF-8 bytes. Supply a strict weak ordering for `sorted(by:)`.

```finch
let word = "e\u{301}🐦ab"
assert(word.first(where: { c in c.utf8.count > 1 }) == .some("e\u{301}"))
assert(word.last(where: { c in c.utf8.count > 1 }) == .some("🐦"))
assert(word.filter { c in c.utf8.count == 1 } == "ab")
assert(word.map { c in c.utf8.count } == [3, 4, 1, 1])
assert("b🐦a".sorted() == ["a", "b", "🐦"])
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

func main() {
    precondition(strings.parseFloat64("3.5e2") == .some(350.0))
    precondition(strings.parseFloat64("350ms").isNone)
}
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

### Reading any type from text

A type with one text form implements `FromText`. Its `parse` reads the whole
text and returns the value or a reason that a person can read.

```finch,ignore
pub trait FromText {
    associatedtype Failure: Display
    static func parse(_ text: String) -> Result<Self, Failure>
}
```

All integer types, `Float64`, `decimal.Decimal`, `bignum.BigInt`, `BigUInt`
and `BigDecimal`, `uuid.Uuid`, `ip.IpAddress`, `IpPrefix` and `SocketAddress`,
`http.Url`, `uri.Uri`, `io.HostPort` and `asn1.ObjectIdentifier` implement it.
One function can then read a setting of any of these types, or of your own.

```finch
import strings
import decimal

struct Percent: Equatable, Debug { let value: UInt8 }

impl FromText for Percent {
    static func parse(_ text: String) -> Result<Percent, String> {
        let value = UInt8.parse(text).mapError { error in error.description() }?
        return if value <= 100 { .ok(Percent(value: value)) } else { .err("more than 100") }
    }
}

func setting<T: FromText>(_ name: String, in values: [String: String]) -> Result<T, String> {
    guard let text = values[name] else { return .err(f"{name} is missing") }
    return T.parse(text).mapError { error in f"{name}: {error}" }
}

func main() {
    let values = ["share": "120", "price": "19.90", "copies": "300"]
    let price: Result<decimal.Decimal, String> = setting("price", in: values)
    precondition(price.isOk)
    let share: Result<Percent, String> = setting("share", in: values)
    precondition(share == .err("share: more than 100"))
    let copies: Result<UInt8, String> = setting("copies", in: values)
    precondition(copies == .err("copies: integer is out of range"))
}
```

`Failure` follows from the signature of `parse`. The trait does not promise
that `T.parse(f"{value}")` gives `value` back. A date has several text forms,
so `datetime` names each one, and its types do not implement `FromText`.
[Command-line options](cli.md#options-of-any-type) use the same trait.

**Reject** a type without the trait. The error names the missing bound.

```finch,compile_fail
import strings

struct Badge { let number: Int }

func read<T: FromText>(_ text: String) -> T? { T.parse(text).ok() }

func main() {
    let badge: Badge? = read("7")
}
```

### Code points and text

Use `ord` for exactly one Unicode scalar and `chr` for the reverse direction.
A single displayed character can contain several scalars. When that happens,
iterate over `.scalars` to see each code point.

```finch
import strings

func main() {
    precondition(strings.ord("x") == .some(120))
    precondition(strings.chr(0x1F426) == .some("🐦"))
    precondition(strings.ord("e\u{301}") == nil)
    precondition(strings.chr(0xD800) == nil)
}
```

### Functions

| Function | Signature | Description |
| :--- | :--- | :--- |
| `ord` | `pub func ord(_ text: String) -> Int?` | Code point of exactly one Unicode scalar. |
| `chr` | `pub func chr(_ code: Int) -> String?` | One scalar as text, or `nil` for a surrogate or an out-of-range number. |
| `parseFloat64` | `pub func parseFloat64(_ text: String) -> Float64?` | Parses a finite decimal with optional sign, decimal point and exponent. Rejects whitespace, NaN, infinity and overflow. Underflow rounds to a subnormal or signed zero. |
| `parseInt` | `pub func parseInt(_ text: String) -> Result<Int, ParseIntError>` | Parses a base-10 signed integer with overflow checking. |
| `parseInt` | `pub func parseInt(utf8 bytes: [UInt8], in range: Range<Int>) -> Int?` | Parses a base-10 integer in place, without a `String` for it. Returns `nil` for text that is not an `Int` and for a range outside the array. |
| `parseInt` | `pub func parseInt(_ text: String, radix: Int) -> Result<Int, ParseIntError>` | Parses a signed integer in base `radix` (`2...36`). Returns `.err(.invalidRadix(radix))` outside `2...36`. |
| `formatInt` | `pub func formatInt(_ value: Int, radix: Int) -> String` | Formats `value` in base `radix` (`2...36`). |
| `padLeft` | `pub func padLeft(_ text: String, toLength width: Int, with pad: String) -> String` | Adds `pad` on the left to reach `width` grapheme clusters. An empty fill or one that cannot increase the width leaves `text` unchanged. |
| `padRight` | `pub func padRight(_ text: String, toLength width: Int, with pad: String) -> String` | Adds `pad` on the right using the same rules as `padLeft`. |
| `trimPrefix` | `pub func trimPrefix(_ text: String, prefix: String) -> String` | Removes a single leading `prefix` if present; otherwise returns `text`. |
| `trimSuffix` | `pub func trimSuffix(_ text: String, suffix: String) -> String` | Removes a single trailing `suffix` if present; otherwise returns `text`. |
| `splitOnce` | `pub func splitOnce(_ text: String, separator: String) -> (String, String)?` | Splits `text` on the first occurrence of `separator`, returning `(before, after)` or `nil`. |
| `splitLast` | `pub func splitLast(_ text: String, separator: String) -> (String, String)?` | Split on the last exact match. Both split helpers return `nil` for an empty or missing separator. Either side may be empty. |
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
precondition(strings.parseFloat64("-1.25e2") == .some(-125.0))
precondition(strings.parseFloat64("1e500").isNone)
let n = parseInt("ff", radix: 16)?       // 255
let padded = padLeft("42", toLength: 5, with: "0")  // "00042"
let stripped = trimPrefix("https://finch.dev", prefix: "https://")
assert(stripped == "finch.dev")
# let _ = padded
# return .ok(n)
# }
```
