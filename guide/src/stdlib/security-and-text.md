# Hashing, Cryptography, Compression & Regex (`hash`, `crypto`, `compress`, `regex`)

```finch
import hash
import crypto
import compress
import regex
```

These modules pair misuse-resistant Finch trait APIs with battle-tested Rust cryptographic, compression, and finite-automaton regex engines linked via `finch-rt`.

---

## Hashing & MACs (`import hash`)

| Algorithm / Trait | Key APIs |
| :--- | :--- |
| Cryptographic digests (`ByteHasher`) | `sha256`, `sha256Hex`, `sha384`, `sha512`, `blake3`, `blake3Hex` |
| Fast non-cryptographic (`FastHasher64`) | `Crc32` (IEEE `0xCBF43926`), `Fnv1a64`, `XxHash64` |
| Message authentication (`MacAlgorithm`) | `hmacSha256(key:data:)`, `hmacSha512(key:data:)`, `blake3Keyed(key:data:)`, constant-time `verifyHmacSha256` / `verifyMacWith` |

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
| AEAD (`AeadCipher`) | `SymmetricKey.generate()`, `ChaCha20Poly1305` (default), `Aes256Gcm` — `.seal(key:plaintext:)` automatically generates and prefixes a 12-byte nonce. |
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
| `gzipWithLevel` / `gunzipWithLimit` | Explicit compression level (`0...9`) and bounded decompression limit. |
| `gzipString` / `gunzipString` | Strict UTF-8 string convenience helpers. |
| `zlibCompress` / `zlibDecompress`, `deflate` / `inflate` | Zlib and raw RFC 1951 deflate codecs. |

```finch
import compress

func roundTripGzip(_ data: [UInt8]) -> Result<[UInt8], compress.CompressError> {
    let compressed = compress.gzip(data)?
    return compress.gunzip(compressed)
}
```

---

## Linear-Time Regular Expressions (`import regex`)

`regex` wraps Rust's finite-automaton `regex` crate (guaranteed linear-time matching, immune to ReDoS catastrophic backtracking) with `Regex`, `RegexOptions`, `Captures`, `Match`, `TextPattern`, and `regex.escape`:

```finch
import regex

func extractTag(_ text: String) -> Result<String?, regex.RegexError> {
    let re = regex.Regex.compile("v([0-9]+\\.[0-9]+)")?
    match re.captures(text) {
        case let .some(caps) => {
            if let g = caps.get(1) {
                return .ok(.some(g.text))
            }
            return .ok(nil)
        }
        case .none => {
            return .ok(nil)
        }
    }
}
```
