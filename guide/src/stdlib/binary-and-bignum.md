# Binary Data, Memory, Iterators & Big Numbers (`bytes`, `mem`, `bignum`, `iter`)

```finch
import bytes
import mem
import bignum
import iter
```

These modules provide low-level binary serialization, secure constant-time memory utilities and pooling, Rust `num-bigint`-backed arbitrary-precision arithmetic, and composable functional sequence algorithms.

---

## Binary Framing & IEEE-754 Packing (`import bytes`)

`bytes` provides cursor-based `ByteWriter` and `ByteReader` (big-endian and little-endian integers, IEEE-754 `Float64` backed by hardware `Float64.toBits()`/`Float64.fromBits(_:)`, length-prefixed buffers, C-strings, ULEB128/ZigZag varints), Python `struct`-style `pack`/`unpack`/`calcSize`, canonical `hexdump`, and the `BinaryPackable` trait.

| API | Description |
| :--- | :--- |
| `ByteWriter.empty()` / `fromBytes(_:)` | Mutable binary encoder (`writeU8`..`writeU64BE`/`LE`, `writeF64BE`/`LE`, `writeCString`, `writeUleb128`, `toBytes()`). |
| `ByteReader.fromBytes(_:)` | Checked binary decoder returning `Result<_, PackError>` without mutating cursor on EOF. |
| `bytes.pack(_ format: String, _ values: [PackValue])` / `unpack` / `calcSize` | Format-string binary struct packing (`>`, `<`, `B`, `H`, `I`, `Q`, `q`, `d`, `s`). |
| `bytes.float64ToBits(_:)` / `bytes.float64FromBits(_:)` | Exact IEEE-754 binary64 bit conversion (forwarding to `Float64.toBits()` / `Float64.fromBits(_:)`). |
| `bytes.hexdump(_:)` | Canonical 16-byte-per-line hex + ASCII dump. |

```finch
import bytes

func encodeHeader(version: UInt16, payloadLen: UInt32) -> [UInt8] {
    let w = bytes.ByteWriter.empty()
    w.writeU16BE(version)
    w.writeU32BE(payloadLen)
    return w.toBytes()
}
```

---

## Secure Memory, Constant-Time Compare & Pooling (`import mem`)

`mem` provides constant-time equality backed by `finch-rt`'s branchless XOR kernel, volatile zeroization (`write_volatile` + memory fence), `SecretBytes` (redacted `Display`/`Debug` + `Drop`), `RingBuffer<T>`, `BytePool`, generational `Slab<T>`, and `ByteSize`.

| API | Description |
| :--- | :--- |
| `mem.constantTimeEq(_:_:) -> Bool` | Branchless constant-time byte-slice comparison (prevents timing leaks on MACs and tokens). |
| `SecretBytes` | Wrapper for sensitive key material that redacts output (`[REDACTED]`) and wipes storage on `.wipe()` / `Drop`. |
| `RingBuffer<T>`, `BytePool`, `Slab<T>`, `ByteSize` | Bounded FIFO ring buffer, scrubbed reusable byte-buffer pool, ABA-safe generational arena, and human-readable byte sizes. |

```finch
import mem

func verifyTag(_ actual: [UInt8], _ expected: [UInt8]) -> Bool {
    return mem.constantTimeEq(actual, expected)
}
```

---

## Arbitrary-Precision Numbers (`import bignum`)

`bignum` delegates heavy multi-limb arithmetic, division, radix parsing/formatting, modular exponentiation, and Bézout/modular inverse operations directly to Rust `num-bigint` in `finch-rt`:

| Type | Key APIs |
| :--- | :--- |
| `BigUInt` | `parse`, `fromInt`, `add`, `sub`, `mul`, `divRem`, `pow`, `modPow`, `gcd`, `lcm`, `bitLength`, `toRadixString`. |
| `BigInt` | Signed arbitrary-precision integer with `divRem` (truncating), `divRemEuclid`, `extendedGcd`, `modInverse`, `Encode`/`Decode`. |
| `BigDecimal` | Exact base-10 decimal arithmetic (`RoundingMode` incl. `.halfEven` banker's rounding) for financial calculations. |
| `NumericRing` | Shared algebraic trait implemented by `BigUInt`, `BigInt`, and `BigDecimal`. |

```finch
import bignum

func exactMoneySum() -> Result<String, bignum.BigNumError> {
    let a = bignum.BigDecimal.parse("0.10")?
    let b = bignum.BigDecimal.parse("0.20")?
    return .ok(a.add(b).toString())
}
```

---

## Composable Sequence Algorithms (`import iter`)

`iter` supplies pure-Finch functional combinators and lazy adapters over arrays and iterables (`chunked`, `windowed`, `enumerate`, `zipLongest`, `takeWhile`, `dropWhile`, `scan`, `flatMap`, `dedup`, `intersperse`, `minBy`, `maxBy`, `fold`, `partition`).

```finch
import iter

func batchIds(_ ids: [Int]) -> [[Int]] {
    return iter.chunked(ids, size: 2)
}
```
