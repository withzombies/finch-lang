# Hashing, Cryptography, Compression & Regex (`hash`, `crypto`, `compress`, `regex`)

[API reference](../api/index.md) · [`regex`](../api/regex.md) · [`hash`](../api/hash.md) · [`crypto`](../api/crypto.md) · [`compress`](../api/compress.md)

Treat a run of commas or spaces as one separator when reading a list of
tags.

```finch
import regex

func main() -> Result<Void, regex.RegexError> {
    let separator = regex.Regex.compile("[, ]+")?
    let tags = separator.split("swift,  finch wren")
    precondition(tags == ["swift", "finch", "wren"])
    return .ok(())
}
```

These modules pair misuse-resistant Finch trait APIs with battle-tested Rust cryptographic, compression, and finite-automaton regex engines linked via `finch-rt`.

---

## Hashing & MACs (`import hash`)

| Algorithm / Trait | Key APIs |
| :--- | :--- |
| Cryptographic digests (`ByteHasher`) | `sha256`, `sha256Hex`, `sha384`, `sha512`, `sha3_256`, `sha3_384`, `sha3_512`, `blake3`, `blake3Hex`. `sha1` and `sha1Hex` for existing formats only |
| Fast non-cryptographic (`hash64(_:)`, and `ByteHasher`) | `Crc32` (IEEE `0xCBF43926`), `Fnv1a64`, `XxHash64` |
| Message authentication (`MacKey`) | `hmacSha256(key:data:)`, `hmacSha512(key:data:)`, `blake3Keyed(key:data:)`, constant-time `verifyHmacSha256`. `HmacSha256Key`, `HmacSha512Key` and `Blake3Key` hold a key |

A `MacKey` holds the key together with its algorithm, like a signing key.
Use one where a key serves many messages, or to accept any algorithm. HMAC
takes a key of any length, so making one and using it cannot fail. BLAKE3
needs exactly 32 bytes, and `Blake3Key.fromBytes` checks that once.

```finch
import hash

func accepts<K: hash.MacKey>(_ body: [UInt8], tag: [UInt8], from keys: [K]) -> Bool {
    keys.contains(where: { key in key.verify(message: body, tag: tag) })
}

func main() {
    let current = hash.HmacSha256Key.fromBytes("a key from a secret store".utf8.toArray())
    let previous = hash.HmacSha256Key.fromBytes("the key of last month".utf8.toArray())
    let body = "order received".utf8.toArray()
    precondition(accepts(body, tag: previous.tag(body), from: [current, previous]))
    precondition(!accepts(body, tag: [], from: [current, previous]))
}
```

Use SHA-256, SHA3-256 or BLAKE3 for anything you design. SHA-2 and SHA-3 are
separate standards, so their digests of the same bytes differ. SHA-1 is there for formats
that already require it. An attacker can construct two inputs with the
same SHA-1 digest, so a match is not evidence that content is authentic.
A Git blob ID is one such format.

```finch
import hash

func gitBlobId(_ content: [UInt8]) -> String {
    let header = f"blob {content.count}\0".utf8.toArray()
    return hash.sha1Hex(header.appending(contentsOf: content))
}

func main() {
    precondition(gitBlobId([]) == "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391")
}
```

For incremental IEEE CRC-32, start at `UInt32(0)` and pass each chunk to
`hash.crc32Update(previous, with: chunk)`. The result matches `hash.crc32`
on the concatenated bytes. The [ZIP reader](archives.md) uses the same
operation as it expands an entry.

```finch
import hash

func digestSummary(_ payload: [UInt8]) -> (String, String) {
    return (hash.sha256Hex(payload), hash.blake3Hex(payload))
}
```

---

## Misuse-Resistant Cryptography (`import crypto`)

`crypto` provides safe defaults with automatic CSPRNG nonces, redacted keys, and RFC-compliant primitives:

| Primitive | Key APIs |
| :--- | :--- |
| OS CSPRNG | `randomBytes(_:)`, `randomU64()`, `randomInt(in:)`, `randomHex(_:)` |
| AEAD (`AeadCipher`) | `SymmetricKey.generate()`, `ChaCha20Poly1305` (default), `Aes256Gcm` — `.seal(key:plaintext:)` automatically generates and prefixes a 12-byte nonce. A cipher of your own supplies `sealDetached` and `openDetached` and gets `seal` and `open`. |
| Signatures (`DigitalSigner` / `SignatureVerifier`) | `Ed25519SigningKey.generate()`, `.sign(_:)`, `.publicKey().verify(message:signature:)` |
| Key Exchange & KDF | `X25519SecretKey.generate()` (rejects low-order points), `hkdfSha256`, `deriveSharedSessionKey` |
| Password Hashing | `Argon2Params`, `hashPassword`, `verifyPassword` (PHC string format) |

```finch
import crypto

func sealAndOpen(_ plaintext: [UInt8]) -> Result<[UInt8], crypto.CryptoError> {
    let key = crypto.SymmetricKey.generate()?
    let cipher = crypto.ChaCha20Poly1305()
    let sealed = cipher.seal(key: key, plaintext: plaintext)?
    return cipher.open(key: key, sealed: sealed)
}
```

---

## Compression (`import compress`)

`compress` supports gzip, zlib, and raw deflate via the `CompressionCodec` trait (`GzipCodec`, `ZlibCodec`, `DeflateCodec`) with built-in decompression-bomb size limits (`maxOutputBytes`, default 64 MiB):

| Function | Signature |
| :--- | :--- |
| `gzip` / `gunzip` | `gzip(_ input: [UInt8]) -> Result<[UInt8], CompressError>` / `gunzip(_ input: [UInt8]) -> Result<[UInt8], CompressError>` |
| `gzipWithLevel` / `gunzip(_:maxOutputBytes:)` | Explicit compression level (`0...9`) and bounded decompression limit. |
| `gzipString` / `gunzipString` | Strict UTF-8 string convenience helpers. |
| `zlibCompress` / `zlibDecompress`, `deflate` / `inflate` | Zlib and raw RFC 1951 deflate codecs. |

```finch
import compress

func roundTripGzip(_ data: [UInt8]) -> Result<[UInt8], compress.CompressError> {
    let compressed = compress.gzip(data)?
    return compress.gunzip(compressed)
}
```

You can set `maxOutputBytes` anywhere from zero through `Int.max`.
The decoder allocates space as it produces bytes. A limit of zero
accepts only empty output.

One gzip file can contain several independently compressed parts, called
members. `gunzip` reads all of them in order. The limit counts their
**combined** output. A corrupt final member fails the whole call, even
if the first member was valid. `gunzipString` checks UTF-8 after combining
the bytes, so a character may cross a member boundary.

`zlibDecompress` and `inflate` read one stream, because these formats have no members.
Bytes after its end are an error, such as zeros that fill a block. Cut them off first if
your format has them.

```finch
import compress

func main() -> Result<Void, compress.CompressError> {
    let first = compress.gzipString("red")?
    let last = compress.gzipString("wing")?
    let file = first.appending(contentsOf: last)
    precondition(compress.gunzipString(file, maxOutputBytes: 7) == .ok("redwing"))
    precondition(compress.gunzip(file, maxOutputBytes: 6) == .err(.outputLimitExceeded(6)))
    return .ok(())
}
```

### Hashing and compressing a stream

`hash.Sha256.streaming()` creates a task-local `io.ByteWriter`.
`finalize()` seals it and returns 32 bytes. `finalizeHex()` returns
the same digest in lowercase hexadecimal. Both methods can be repeated.
Further writes return `.err(.closed)`.

`compress.gzipWriter(sink)` is another byte writer. Its `use` block
forwards the remaining bytes and the gzip trailer on success. A full
disk can still fail that last write, so check the result of the whole
block. A body error or cancellation releases the encoder without more
writes. When the stream spans several calls, call `finish()` yourself
after the last chunk. Repeating a successful `finish()` adds no bytes.

```finch
import bytes
import compress
import hash
import io

func main() -> Result<Void, IOError> {
    let source = bytes.ByteReader.fromBytes("abc".utf8.toArray())
    let raw = bytes.ByteWriter.empty()
    let packed = bytes.ByteWriter.empty()
    let sha = hash.Sha256.streaming()
    let n = compress.gzipWriter(packed).use { gzip in
        let sinks = io.teeWriter(raw, io.teeWriter(sha, gzip))
        return io.pumpBytes(from: source, to: sinks)
    }?
    assert(n == 3)
    assert(sha.finalizeHex() == hash.sha256Hex(raw.toBytes()))

    let decoder = compress.gzipReader(bytes.ByteReader.fromBytes(packed.toBytes()))
    let limited = io.limitReader(decoder, maxBytes: n)
    let restored = bytes.ByteWriter.empty()
    let count = io.pumpBytes(from: limited, to: restored)?
    assert(count == n && restored.toBytes() == raw.toBytes())
    return .ok(())
}
```

`compress.gzipReader(source)` pulls compressed bytes only when needed.
Each read returns at most the requested count and at most 64 KiB.
Read through EOF to validate the checksums and lengths of all members.
Invalid headers, truncated input or a corrupt trailer return an `IOError`.
An underlying reader or writer error passes through unchanged.

For untrusted input, put `io.limitReader` around the **decoded** reader
to bound total output. At the exact limit it probes one more byte.
If that byte exists, the reader returns `.err(.limitExceeded)` and keeps
the byte out of every sink. A failed write can leave a prefix at earlier
sinks. Discard staged files when any part of the operation fails.

---

## Linear-Time Regular Expressions (`import regex`)

Use `regex.Regex.compile` for a pattern string or `regex.Regex.build` to
compose named parts. Both return `Result<regex.Regex, regex.RegexError>`.
The resulting `Regex` has the same search, capture, split and replacement
operations. Build it once and reuse it.

### Build a pattern from parts

Suppose you want to accept `v12.5` and `v12.5-rc`. The prefix and the dot
are literal text. Each number needs at least one ASCII digit. A suffix
may be absent, but when present it must contain both a dash and a label.

```finch
import regex

func main() -> Result<Void, regex.RegexError> {
    let number: [regex.RegexPart] = [.oneOrMore([.asciiDigit])]
    let tag = regex.Regex.build([
        .start, .text("v"),
        .capture("major", number),
        .text("."),
        .capture("minor", number),
        .optional([.text("-"), .oneOf(["dev", "rc"])]),
        .end,
    ])?

    precondition(tag.isMatch("v12.5"))
    precondition(tag.captures("v12.5-rc")?.namedText("major") == .some("12"))
    precondition(!tag.isMatch("v12X5"))
    precondition(!tag.isMatch("v12.5-"))
    return .ok(())
}
```

The surrounding brackets describe an ordered sequence. A repetition
applies to **the entire sequence** inside its brackets. For instance,
`.manyOf([.text("ab")])` matches zero or more copies of `ab`. Add
`.start` and `.end` to require a full match. Without them, `isMatch`
searches for a match anywhere in the input.

| Part | Meaning |
| --- | --- |
| `.text("a.b")` | Literal `a.b`, including the dot. Use this for input supplied by a caller. |
| `.oneOf(["jpg", "png"])` | Either whole word, tried in order. |
| `.anyOf("._-")`, `.noneOf("._-")` | One Unicode scalar inside or outside the given set. A dash is literal. |
| `.choice([[.text("#"), .digit], [.letter]])` | Either a hash followed by a digit or one letter. |
| `.digit`, `.asciiDigit` | A Unicode decimal digit or a digit from `0` through `9`. |
| `.letter`, `.wordCharacter`, `.whitespace`, `.anyCharacter` | Unicode letter, word character, whitespace, or a single scalar subject to the newline option. |
| `.optional(parts)`, `.manyOf(parts)`, `.oneOrMore(parts)` | Zero or one, zero or more, or at least one occurrence. |
| `.exactly(3, parts)`, `.between(2, 4, parts)` | A fixed count or an inclusive count range. |
| `.group(parts)`, `.capture("id", parts)` | A numbered capture or a capture accessible by name and number. Group zero is the full match. |
| `.raw("[A-Z]+")` | A complete pattern fragment. Alternatives and flags stay inside this part. |

**Reject** `.oneOf([])`, an empty character set, a negative count, an
inverted range or an invalid capture name. The builder returns
`.err(.invalidPattern(...))`. Each `.raw` fragment must compile on its
own. Pass plain text to `.text` without pre-escaping it.

### Use pattern strings and options

Here the first pattern is a string. The second mixes a pattern fragment
with literal choices. A flag applies to the whole compiled pattern.

```finch
import regex

func main() -> Result<Void, regex.RegexError> {
    let options = regex.RegexOptions(caseInsensitive: true)
    let direct = regex.Regex.compileWith("[a-z]+\\.(jpg|png)", options: options)?
    let built = regex.Regex.buildWith([
        .raw("[a-z]+"), .text("."), .group([.oneOf(["jpg", "png"])]),
    ], options: options)?
    let file = "Bird.JPG"
    precondition(direct.isMatch(file) && built.isMatch(file))
    precondition(built.captures(file)?.textAt(1) == .some("JPG"))
    return .ok(())
}
```

`Regex.pattern()` returns the generated pattern when you want to inspect
it. For string patterns, `regex.escape` quotes literal text. See the
[full regex API](../api/regex.md) for capture offsets, and
replacement syntax.
