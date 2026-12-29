# Binary Data, Memory, Iterators & Big Numbers (`bytes`, `endian`, `mem`, `bits`, `bignum`, `iter`)

[API reference](../api/index.md) · [`iter`](../api/iter.md) · [`bignum`](../api/bignum.md) · [`bits`](../api/bits.md) · [`bytes`](../api/bytes.md) · [`endian`](../api/endian.md) · [`mem`](../api/mem.md)

A two-byte length in network byte order puts the high byte first.

```finch
import bytes

func main() {
    let writer = bytes.ByteWriter.empty()
    writer.writeU16BE(UInt16(258))
    let wire = writer.toBytes()
    precondition(wire == [0x01, 0x02])
    let reader = bytes.ByteReader.fromBytes(wire)
    precondition(reader.readU16BE() == .ok(UInt16(258)))
}
```

These modules provide low-level binary serialization, secure constant-time memory utilities and pooling, Rust `num-bigint`-backed arbitrary-precision arithmetic, and composable functional sequence algorithms.

---

## Reading one field at an offset (`import endian`)

The same four bytes can encode two different numbers. The first byte
carries the most weight in `.big` order and the least in `.little` order.
A field may start on any byte, including the odd offset in this example.

```finch
import endian
import bytes

func main() {
    let frame: [UInt8] = [255, 1, 2, 3, 4]
    let order: bytes.Endian = .little
    guard let word = endian.readU32(frame, at: 1, order: order) else { return }
    precondition(word == UInt32(67305985))
    let big = endian.encodeU32(word, order: .big)
    precondition(big[0] == UInt8(4))
    let patch = endian.writeU16(UInt16(0), into: frame, at: 1, order: .little)
    precondition(patch.unwrapOr([])[1] == UInt8(0))
    precondition(frame[1] == UInt8(1))
    precondition(endian.readU32(frame, at: 2, order: .big) == nil)
}
```

`bytes.Endian` aliases `endian.Endian`. The same operations work for
`U16`, `U32`, `U64`, `I16`, `I32`, `I64`, `F32` and `F64`. For a
different field type, change the suffix in each function name.

| Operation | Result |
| --- | --- |
| `readU32(_:at:order:)` | A `UInt32?` read from four consecutive bytes |
| `encodeU32(_:order:)` | A fresh four-byte array |
| `appendU32(_:to:order:)` | The input followed by four bytes |
| `writeU32(_:into:at:order:)` | A replacement array containing the new field, with its prefix and suffix intact |

Read and overwrite return `nil` if the offset is negative or too few
bytes remain. An overwrite never grows its destination. **Reject** a
missing `order:` or a `UInt64` argument to `encodeU32`. Choose the order
and check that the value fits before narrowing it.

### Floating-point fields

`Float32` is a binary32 word stored as a value type. Use
`Float32.fromBits(_:)` and `toBits()` to preserve every bit, including
the sign of zero and NaN payloads. Equality on this wrapper compares
the stored bits. For arithmetic, `toFloat64()` widens the value exactly.
`Float32.fromFloat64(_:)` rounds to the nearest binary32 value with
ties going to the even significand. Overflow rounds to infinity.
Widening a NaN left-aligns its fraction. Narrowing preserves the sign
and the top 23 fraction bits, setting the lowest bit if truncation would
turn a NaN into infinity.

```finch
import endian

func main() {
    let x = Float32.fromFloat64(1.5)
    precondition(x.toBits() == UInt32(0x3fc00000))
    let wire = endian.encodeF32(x, order: .big)
    guard let y = endian.readF32(wire, at: 0, order: .big) else { return }
    precondition(y.toFloat64() == 1.5)
}
```

## Binary Framing & IEEE-754 Packing (`import bytes`)

`bytes` provides cursor-based `ByteWriter` and `ByteReader` (big-endian and little-endian integers, IEEE-754 `Float64` backed by hardware `Float64.toBits()`/`Float64.fromBits(_:)`, length-prefixed buffers, C-strings, ULEB128/ZigZag varints), Python `struct`-style `pack`/`unpack`/`calcSize`, canonical `hexdump`, and the `BinaryPackable` trait.

| API | Description |
| :--- | :--- |
| `ByteWriter.empty()` / `fromBytes(_:)` | Mutable binary encoder (`writeU8`..`writeU64BE`/`LE`, `writeF32BE`/`LE`, `writeF64BE`/`LE`, `writeCString`, `writeUleb128`, `toBytes()`). |
| `ByteReader.fromBytes(_:)` | Checked binary decoder returning `Result<_, PackError>` without mutating cursor on EOF. |
| `ByteQueue()` | Bytes that arrive in pieces. `appending(_:)` adds at the end, `take(_:)` removes from the front and `index(of:)` finds a delimiter, without copying the bytes that stay. |
| `bytes.pack(_ format: String, _ values: [PackValue])` / `unpack` / `calcSize` | Format-string binary struct packing (`>`, `<`, `B`, `H`, `I`, `Q`, `q`, `d`, `s`). |
| `bytes.hexdump(_:)` | Canonical 16-byte-per-line hex + ASCII dump. |

`ByteQueue.index(of:from:limit:)` counts from the first unread byte.
It searches only unread offsets in `from..<limit`. A negative start
therefore starts at zero, and an empty interval returns `nil`.

```finch
import bytes

func main() {
    let (rest, _) = bytes.ByteQueue().appending([7, 8]).take(1)
    precondition(rest.index(of: 7, from: -1).isNone)
    precondition(rest.index(of: 8) == .some(0))
    precondition(rest.index(of: 8, from: Int.max).isNone)
}
```

Each successful read advances by the field's wire width. For example,
`readF32BE()` consumes four bytes. If a ULEB128 or ZigZag number ends
midway through a field or exceeds 64 bits, the reader keeps its position
at the start of that field. You can keep the unread bytes for the next chunk.

`writeCString(_:)` writes UTF-8 followed by a zero byte. It rejects embedded
zeros. `readCString()` validates the UTF-8 and consumes the terminator.
On malformed input it returns `.err(.invalidUtf8)` and leaves the field
available to `readCStringBytes()`, which can read arbitrary bytes up to
the terminator.

```finch
import bytes

func encodeHeader(version: UInt16, payloadLen: UInt32) -> [UInt8] {
    let w = bytes.ByteWriter.empty()
    w.writeU16BE(version)
    w.writeU32BE(payloadLen)
    return w.toBytes()
}

func main() {
    let reader = bytes.ByteReader.fromBytes([42, 0x80, 0x81])
    precondition(reader.readU8().unwrapOr(0) == UInt8(42))
    precondition(reader.readUleb128().isErr)
    precondition(reader.position() == 1)
    precondition(reader.remaining() == 2)
}
```

---

## Secure Memory, Constant-Time Compare & Pooling (`import mem`)

`mem` provides constant-time equality backed by `finch-rt`'s branchless XOR kernel, volatile zeroization (`write_volatile` + memory fence), `SecretBytes` (redacted `Display`/`Debug`, wiped on release), `Secret<T>`, `BytePool`, generational `Slab<T>`, and `ByteSize`.

| API | Description |
| :--- | :--- |
| `mem.constantTimeEq(_:_:) -> Bool` | Branchless constant-time byte-slice comparison (prevents timing leaks on MACs and tokens). |
| `SecretBytes` | Wrapper for sensitive key material that redacts output (`[REDACTED]`). The last release overwrites it. See [below](#wipe-a-secret-from-memory). |
| `Secret<T>` | Holds a password or token that must not be printed. See [Keep a value secret](observability.md#keep-a-value-secret). |
| `BytePool`, `Slab<T>`, `ByteSize` | Scrubbed reusable byte-buffer pool, ABA-safe generational arena, and human-readable byte sizes. |

```finch
import mem

func verifyTag(_ actual: [UInt8], _ expected: [UInt8]) -> Bool {
    return mem.constantTimeEq(actual, expected)
}
```

### Wipe a secret from memory

`SecretBytes` overwrites its buffer with zeros when the last reference to it
goes away, also when a task is cancelled. If its owner is part of a reference
cycle, that happens when the cycle is collected. Call `wipe()` to do it earlier.

```finch
import mem

func main() {
    let secret = mem.SecretBytes.fromBytes([7, 21, 9])
    let exposed = secret.expose()
    secret.wipe()
    precondition(secret.expose() == [0, 0, 0])
    precondition(exposed == [7, 21, 9])
}
```

An array from `expose()` stays intact for as long as you hold it. Its last
reference wipes it. So does the last reference to a slice or an edited copy
of it.

Only these buffers are wiped. Other copies stay until something else reuses
their memory:

- The `String` you passed to `fromString`, and the array you passed to
  `fromBytes` if you still hold it. `fromBytes(readKey())` takes over the array
  instead of copying it.
- Copies made while the bytes were read or built, for example in a file
  buffer or an array that grew.
- What you make from `expose()`, such as a `String`, an array with more bytes
  appended or a request.
- Registers, task stacks, swap space and core dumps.

Nothing is wiped if the program exits or traps while the secret is alive.

---

## Counting set bits (`import bits`)

`bits.countOnes(_ value: UInt) -> Int` counts the ones in the 64-bit
binary representation of `value`. Its result is between 0 and 64.
For example, 13 has binary digits `1101`, so this program prints `3`.

```finch
import bits

func main() {
    precondition(bits.countOnes(UInt(0)) == 0)
    print(bits.countOnes(UInt(13)))
}
```

---

## Arbitrary-Precision Numbers (`import bignum`)

`bignum` delegates heavy multi-limb arithmetic, division, radix parsing/formatting, modular exponentiation, and Bézout/modular inverse operations directly to Rust `num-bigint` in `finch-rt`:

| Type | Key APIs |
| :--- | :--- |
| `BigUInt` | `+`, `-`, `*`, `/`, `%`, `parse`, `parseRadix`, `fromInt`, `checkedSubtract`, `subtractingClamped`, `divRem`, `pow`, `modPow`, `gcd`, `lcm`, `bitLength`, `toRadixString`. |
| `BigInt` | Signed arbitrary-precision integer with `+`, `-`, `*`, `/`, `%`, unary `-`, `truncatingDivRem`, `euclideanDivRem`, `extendedGcd`, `modInverse`, `Encode`/`Decode`. |
| `BigDecimal` | Exact base-10 decimal arithmetic with `+`, `-`, `*`, unary `-` and `pow` (`RoundingMode` incl. `.halfEven` banker's rounding) for financial calculations. |

`BigUInt.parseRadix(_:radix:)` accepts bases 2 through 36 and allows
`_` digit separators. `toRadixString(_:)` uses lowercase digits without
prefixes or separators and formats zero as `"0"`. Both operations return
`.err(.invalidRadix(radix))` for an invalid base, even for zero.
The fixed-base `toBinary()`, `toString()` and `toHex()` return a `String`
directly.

This program prints `73` because `7 × 36 + 3 = 255`.

```finch
import bignum

func main() -> Result<Void, BigNumError> {
    let n = BigUInt.parseRadix("ff", radix: 16)?
    let text = n.toRadixString(36)?
    let again = BigUInt.parseRadix(text, radix: 36)?
    precondition(again == n)
    precondition(n.toRadixString(1) == .err(.invalidRadix(1)))
    print(text)
    return .ok(())
}
```

**Reject.** The runtime adapter is private to `bignum`. Importing the
module exposes `BigUInt.parseRadix(_:radix:)`. Calling its private
implementation directly produces `E0234`.

```finch,compile_fail
import bignum

func main() {
    let _ = bignum.rt_bignum_parse_radix("ff", radix: 16)
}
```

### Operators

The three types implement the [standard arithmetic
traits](../traits-and-generics.md#arithmetic-operators), so a formula reads
as it does for an `Int`. Each operator has a method of the same meaning:
`adding`, `subtracting`, `multiplied(by:)`, `divided(by:)`,
`remainder(dividingBy:)` and `negated()`. All three have a `zero()`, so
`[a, b].sum()` works.

```finch
import bignum

func main() -> Result<Void, BigNumError> {
    let a = BigInt.parse("123456789012345678901234567890")?
    let b = BigInt.fromInt(1_000_000_007)
    let total = a * b + a - b
    precondition(total == a.multiplied(by: b).adding(a).subtracting(b))
    precondition((a / b) * b + a % b == a)
    precondition(-a + a == BigInt.zero())

    var price = BigDecimal.parse("19.99")?
    price += BigDecimal.parse("0.01")?
    print(f"{total} {price * BigDecimal.fromInt(3)}")
    return .ok(())
}
```

It prints `123456789999999990999999999098876543113 60.00`.

The operators follow those of the built-in numbers:

- `/` and `%` of a `BigInt` round toward zero, as those of an `Int` do. Use
  `euclideanDivRem` for a remainder that is never negative.
- Dividing by zero stops the program. `div`, `rem` and `divRem` return
  `.err(.divisionByZero)` instead.
- `a - b` of two `BigUInt` stops the program when `b` is larger, as the
  subtraction of a `UInt` does. `five.checkedSubtract(six)` returns `nil`,
  and `five.subtractingClamped(six)` returns zero.
- `BigDecimal` has no `/`. A decimal division needs a scale and a rounding:
  use `div(by:scale:rounding:)`.
- Both sides have one type. Convert first: `a + BigInt.fromInt(1)`.

### Exact decimals and rounding

`BigDecimal` stores an integer coefficient and a scale. For example,
`1.20` stores `120` with scale `2`. It compares equal to `1.2`, but keeps
the trailing zero for display. Parse text directly to keep the digits
the caller supplied.

```finch
import bignum

func main() -> Result<Void, BigNumError> {
    let a = BigDecimal.parse("0.10")?
    let b = BigDecimal.parse("0.20")?
    precondition(a.adding(b).toString() == "0.30")

    let tie = BigDecimal.parse("1.245")?
    precondition(tie.round(scale: 2, mode: .halfEven).toString() == "1.24")
    precondition(tie.round(scale: 2, mode: .halfUp).toString() == "1.25")
    let third = BigDecimal.one().div(by: BigDecimal.fromInt(3), scale: 4, rounding: .down)?
    precondition(third.toString() == "0.3333")
    return .ok(())
}
```

Use `.halfEven` to send a tie to the nearest even last digit and
`.halfUp` to send it away from zero. For `-2.1` rounded to an integer,
`.down` goes toward zero (`-2`), `.floor` goes toward negative infinity
(`-3`) and `.ceiling` goes toward positive infinity (`-2`).

When the scale comes from input, prefer `checkedAdd`, `checkedSubtract`,
`checkedMultiply` and `checkedRound`. They return `nil` if the scale would
overflow or an operation needs a power of ten beyond the runtime's
1,000,000-place limit. Their ordinary counterparts trap on those
conditions. `parse` and `div` return `.err(.overflow)` for an unsupported
scale calculation. Division by zero returns `.err(.divisionByZero)`.

The number `1e-1000001` is positive and smaller than half a unit.
Finch can compare it with one or round it to zero without constructing
a million-digit denominator. Adding it to one at full precision would
require expanding one by 1,000,001 places. When the absolute scale exceeds
one million, `toString()` uses the coefficient and exponent to avoid
padding the output with zeros.

```finch
import bignum

func main() -> Result<Void, BigNumError> {
    let tiny = BigDecimal.parse("1e-1000001")?
    precondition(tiny < BigDecimal.one())
    precondition(tiny.checkedRound(scale: 0, mode: .halfEven) == .some(BigDecimal.zero()))
    precondition(tiny.checkedAdd(BigDecimal.one()).isNone)
    precondition(tiny.toString() == "1e-1000001")
    return .ok(())
}
```

---

## Composable Sequence Algorithms (`import iter`)

### Working with an array

These functions return arrays immediately. To split, group or count an
array, use [`collections`](collections.md#collection-algorithms):
`collections.chunked` makes batches, and the last one can be short.
`collections.windowed` advances one item at a time and gives only full windows.

```finch
import iter
import collections

func main() {
    let ids = [4, 4, 8, 4, 9]
    precondition(collections.chunked(ids, size: 2) == [[4, 4], [8, 4], [9]])
    precondition(collections.windowed(ids, size: 3) == [[4, 4, 8], [4, 8, 4], [8, 4, 9]])
    precondition(iter.dedupConsecutive(ids) == [4, 8, 4, 9])
    precondition(collections.frequencies(ids)[4] == .some(3))
}
```

`collections.minByKey` and `collections.maxByKey` evaluate the key once per item and
keep the first item on a tie. `iter.enumerateFrom` gives each item an
`Int` label. The last label can be `Int.max`.

```finch
import collections
import iter

func main() {
    let words = ["fig", "kiwi", "tea"]
    precondition(collections.minByKey(words, key: { w in w.count }) == .some("fig"))
    precondition(collections.maxByKey(words, key: { w in w.count }) == .some("kiwi"))
    let numbered = iter.enumerateFrom(words, start: Int.max - 2)
    precondition(numbered[2].0 == Int.max && numbered[2].1 == "tea")
}
```

### Keeping a cursor between reads

`iter.pullFromArray` creates a `PullSource`, a cursor that remembers its
position. `for` and `next()` advance that same cursor. `iter.takeNext`
reads up to the requested count from any cursor, and `ranges.toArray`
drains the rest. Once the cursor returns `nil`, later reads return `nil`.

```finch
import iter
import ranges

func main() {
    let events = iter.pullFromArray(["start", "load", "save", "stop"])
    precondition(iter.takeNext(events, count: 1) == ["start"])
    for event in events {
        precondition(event == "load")
        break
    }
    precondition(events.next() == .some("save"))
    precondition(ranges.toArray(events) == ["stop"])
    precondition(events.next().isNone)
}
```

Use `iter.pull(step)` to wrap a closure that returns an optional item.
For your own cursor type, implement [`Cursor`](../traits-and-generics.md#associated-types-and-where-clauses)
and pass it to `iter.pullCursor`. The adapter shares the original cursor's
position and is a `Cursor` itself. To start over each time, use a [factory that opens a fresh
cursor](streams.md#closure-backed-cursors).

### Limiting work

Use [lazy views](ranges.md) for a sequence of transformations. A terminal
operation such as `ranges.reduce` pulls items as needed. For streams,
`iter.streamTake` bounds the number of items read in each traversal.
Use `iter.streamDrop` to skip a prefix, `iter.streamEnumerate` to label
the items, or `iter.streamChunked` to process them in batches.

```finch
import iter
import ranges

func main() {
    let firstThree = ranges.take(1...100, 3)
    precondition(ranges.reduce(firstThree, 0) { sum, n in sum + n } == 6)
    let stream = [10, 20, 30, 40].stream()
    let preview = iter.streamTake(stream, count: 2)
    precondition(preview.toArray() == [10, 20])
    precondition(preview.toArray() == [10, 20])
}
```
