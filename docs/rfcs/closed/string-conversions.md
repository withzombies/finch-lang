# RFC — Converting strings, bytes and Unicode

**Status** — Implemented. See [Converting text and bytes](../../../guide/src/stdlib/strings.md#converting-text-and-bytes)
and [Unicode views](../../../guide/src/stdlib/strings.md#properties--views).

## Delete a decoder from TLS

A certificate arrives as bytes. The [TLS reader](../../../stdlib/tls/tls.finch)
uses the strict UTF-8 constructor to preserve its certificate-specific
errors. It used to construct a quoted JSON string one escape at a time.
The constructor answers the same question directly.

```finch
func main() {
    let raw: [UInt8] = [65, 0, 195, 169, 240, 159, 144, 166]
    let bad: [UInt8] = [65, 255, 66]
    guard let text = String.fromUtf8(raw) else { return }
    print(text == "A\u{0}é🐦")
    print(text.utf8.toArray().count)
    print(text.scalars.count)
    print(String.fromUtf8(bad) == nil)
    print(String.fromUtf8Lossy(bad))
}
```

It prints `true`, `8`, `4`, `true` and `A�B`. The zero byte survives.
The final call asks for replacement. The strict call returns `nil`.

Use `String.fromUtf8(certBytes.0)` at the TLS call site, retaining the
existing `guard` and its certificate-specific error. Do the same for
the key and text lines. Protocol bytes stay binary until the protocol
identifies text. For example, keep ALPN identifiers as bytes internally.
If a display API promises text, document its failure policy. Neither a
record boundary nor a partial network read necessarily ends a character.

The process library needs a domain error. Here is the whole
adapter in a client module.

```finch
import process

func outputText(_ data: [UInt8]) -> Result<String, ProcessError> {
    guard let text = String.fromUtf8(data) else {
        return .err(.invalidUtf8)
    }
    return .ok(text)
}

func main() {
    precondition(outputText([65]).unwrapOr("") == "A")
    precondition(outputText([255]).isErr)
}
```

The [process decoder](../../../stdlib/process/process.finch) keeps strict
decoding separate from diagnostics. The latter display a byte-count
message when the whole input is invalid. Lossy decoding preserves the
valid parts and replaces malformed sequences.

## Which unit do I have?

The string `"e\u{301}🐦"` has two user-perceived characters. The first
uses an ordinary `e` and a combining accent. The bird needs two UTF-16
code units. No implicit normalization takes place.

| Unit | Representation | Contents, in hex where appropriate |
| --- | --- | --- |
| Grapheme cluster | Finch `String` iteration | `"e\u{301}"`, `"🐦"` |
| Unicode scalar | `text.scalars` | `0065 0301 1F426` |
| UTF-8 byte | `text.utf8` | `65 CC 81 F0 9F 90 A6` |
| UTF-16 unit | `text.utf16` | `0065 0301 D83D DC26` |
| UTF-32 unit | `text.utf32` | `00000065 00000301 0001F426` |
| ASCII byte | Checked encoding | First failure at byte 1, the combining mark |

The [guide](../../../guide/src/stdlib/strings.md) defines grapheme iteration,
scalar and UTF-8 views, checked byte slicing and explicit normalization.
Keep those rules. A scalar is one legal Unicode code point. A `UInt32`
can also hold a surrogate or a number above `0x10FFFF`.

## A small set of conversions

Keep the [strict and replacement constructors](../../../guide/src/stdlib/strings.md#converting-text-and-bytes).
Put conversions with an explicit error reason or a named external
encoding in `import strings`. Do not make applications import `json`,
`process` or `fs` to turn bytes into text.

| I have | I want | API |
| --- | --- | --- |
| `String` | Exact bytes | `text.utf8` for a view or `text.utf8.toArray()` for owned bytes |
| `[UInt8]` | Valid UTF-8, failure is ordinary | `String.fromUtf8(data) -> String?` |
| `[UInt8]` | Best-effort UTF-8 | `String.fromUtf8Lossy(data) -> String` |
| `[UInt8]` | Diagnostic on the first bad byte | `strings.decode(data, as: .utf8) -> Result<String, TextError>` |
| `String` | ASCII bytes | `strings.encode(text, as: .ascii) -> Result<[UInt8], TextError>` |
| `[UInt8]` | ASCII text | `strings.decode(bytes, as: .ascii)` |
| `Int` | Exactly one scalar | `UnicodeScalar.fromInt(value) -> UnicodeScalar?`, then `scalar.value() -> Int` |
| `[UnicodeScalar]` | Text | `String.fromScalars(values) -> String` |
| `String` | Typed code units | `text.utf16.toArray() -> [UInt16]` or `text.utf32.toArray() -> [UInt32]` |
| `[UInt16]` or `[UInt32]` | Checked text | `strings.decodeUtf16(units)` or `strings.decodeUtf32(units)`, each returning `Result<String, TextError>` |
| Raw bytes | UTF-16 or UTF-32 with known byte order | `strings.decode(bytes, as: .utf16(.little))` and `.utf32(.big)` |
| Text | Bytes with a known encoding | `strings.encode(text, as: .utf16(.big))`, with the same encoding choices |

The views are lazy. Getting a view is constant time. Counting
UTF-16 or UTF-32 units can scan the string. Never allocate a second
copy just to count. Keep `String.fromUtf8` as the one short spelling
for common code. The former free forwarding functions have been removed.

A wire format stores two UTF-16 units in little-endian order.
The input is the single bird from the table.

```finch
import strings

func main() -> Result<Void, TextError> {
    let raw: [UInt8] = [0x3D, 0xD8, 0x26, 0xDC]
    let bird = strings.decode(raw, as: .utf16(.little))?
    precondition(bird == "🐦")
    precondition(bird.utf16.count == 2)
    precondition(strings.encode(bird, as: .utf16(.little))? == raw)
    precondition(strings.encode(bird, as: .ascii).isErr)
    return .ok(())
}
```

## Failure has a location

Define `TextEncoding` with `.ascii`, `.utf8`, `.utf16(Endian)` and
`.utf32(Endian)`. Share [one Endian definition](endianness.md).
Use `TextError` with the encoding, reason, starting offset and length
of the offending input. Make the unit part of the location, for
example `.bytes(1, 2)` or `.utf16Units(1, 1)`. Encoding errors point
into the original string’s UTF-8. An incomplete unit at end of input
reports the start of that unit and the number of available bytes.
Never include a copy of the input in a diagnostic.

| Input | Strict result | Replacement behavior |
| --- | --- | --- |
| Empty | Empty output | Empty output |
| UTF-8 `41 FF 42` | Bad lead at byte 1 | `"A�B"` |
| UTF-8 `E2 82` at EOF | Incomplete at byte 0, length 2 | One U+FFFD |
| UTF-8 `E2 28 A1` | Bad continuation in a sequence starting at 0 | `"�(�"` |
| UTF-8 `C0 AF` | Invalid overlong encoding | Two U+FFFD |
| UTF-16 units `D83D 0041` | Unpaired high surrogate at unit 0 | `"�A"` |
| UTF-32 unit `00110000` | Scalar out of range at unit 0 | One U+FFFD |
| ASCII `00 7F` | Valid, including NUL and DEL | Identical |
| ASCII `80` | Non-ASCII at byte 0 | One U+FFFD |

Use `strings.decodeLossy(data, as: encoding)` only when the caller
explicitly wants replacement. Apply the [Unicode maximal subpart rule](https://www.unicode.org/versions/latest/core-spec/chapter-3/)
for malformed Unicode, leaving the first following valid unit
available. An incomplete trailing byte group contributes one
replacement. Keep ASCII **encoding** strict. A protocol may choose
an explicit replacement of its own. Printable ASCII, whitespace
and allowed header bytes are separate protocol checks.

**Reject** `strings.decodeUtf16(rawBytes)` for `rawBytes: [UInt8]`.
The function expects `[UInt16]`. Suggest the byte decoder with
explicit order. `UnicodeScalar.fromInt(-1)` and inputs in
`0xD800...0xDFFF` return `nil`. `0x10FFFF` is a legal scalar. Reject
UTF-8 encodings of surrogates and of values above that limit,
as required by [RFC 3629](https://www.rfc-editor.org/rfc/rfc3629).

**Byte order marks.** Every decoder takes an explicit encoding. Decode
a matching initial mark as U+FEFF and leave it in the text. Never guess
an encoding or silently switch byte order. Encoders never prepend one.
A file format that consumes a signature does so once, before decoding.
A mismatch can be a format error even when both byte sequences are
legal Unicode. No locale-dependent default, normalization, terminator
or newline conversion.

## A character can span two reads

A pipe sends the first half of the bird and stalls.
The reader should return the complete `"A"` immediately and keep
the two pending bytes. An input error is final for that decoder.

```finch
import strings

func main() -> Result<Void, TextError> {
    let reader = TextDecoder.new(.utf8)
    precondition(reader.push([65, 0xF0, 0x9F])? == "A")
    precondition(reader.push([0x90, 0xA6, 66])? == "🐦B")
    precondition(reader.finish()? == "")
    return .ok(())
}
```

The decoder is task-local. `push` emits the longest complete prefix
and holds at most three pending bytes. For UTF-16 that can be a high
surrogate and the first byte of its partner. `finish` distinguishes
an incomplete tail from clean EOF. Strict mode reports the first
failure at its absolute stream offset. A failing call returns no
partial string. Previous successful calls remain delivered. In
`.replace` mode, emit the same text as a one-shot lossy conversion,
regardless of partitioning. Reject calls after failure or finish as
`.closed`. Never retain the caller’s whole buffer or a borrowed slice
across reads. Grapheme segmentation remains the next layer. A later
combining mark can extend an earlier cluster.

[Rust’s Utf8Error](https://doc.rust-lang.org/std/str/struct.Utf8Error.html)
gives a useful distinction between an invalid sequence and a short
tail. [Python incremental decoders](https://docs.python.org/3/library/codecs.html#incrementaldecoder-objects)
make finalization explicit. [Go’s UTF-16 library](https://pkg.go.dev/unicode/utf16)
shows the utility of typed units. Finch should make the strict path the
short one and keep replacement visible.

## Migration and tests

1. Reuse the [existing runtime constructors](../../../crates/finch-rt/src/collections/string.rs)
   and the strict validator behind them. Return positions from that
   validator for detailed errors. The optional path can discard
   metadata. Avoid an extra decode or array copy just to validate.
   Keep [encoding.validateUtf8](../../../stdlib/encoding/encoding.finch)
   as a validation-only path sharing the same decisions.
2. Replace duplicate decoding in [TLS](../../../stdlib/tls/tls.finch),
   [process](processes.md), [fs](../../../stdlib/fs/fs.finch)
   and [HTTP](../../../stdlib/http/http.finch). Leave protocol
   framing, error mapping and maximum sizes local. Route ASCII
   helpers in `hash` and `crypto` through the common policy only
   after checking their existing fallback bytes.
3. [Transport](../../../stdlib/io/transport.finch) and
   [ASN.1](../../../stdlib/asn1/asn1.finch) already delegate
   strict decoding. [Regex](../../../stdlib/regex/regex.finch)
   now uses lossy decoding. The unused scalar helpers and their
   JSON import have been removed.
4. Run the table through every split position, including empty
   chunks and one-byte reads. Differentially test the one-shot and
   streaming decoders on all valid scalar values, overlong input,
   unpaired surrogates, boundary values and both byte orders. Include
   NUL and composed/decomposed text. Assert that a valid string makes
   a byte-exact round trip. Exercise the view iteration regressions
   in [the cursor proposal](cursors.md) directly, including generic
   loops. See [Kani and native checks](../../kani-regressions.md) for which
   operations can be proved at the runtime boundary.
