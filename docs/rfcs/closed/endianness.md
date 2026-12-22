# RFC — Reading and writing numbers in byte order

**Status** — Implemented. See [reading one field at an offset](../../../guide/src/stdlib/binary-and-bignum.md#reading-one-field-at-an-offset-import-endian) for the shared `Endian` type, checked integer and floating-point operations and the `bytes.Endian` alias.

## Why hashing needs a simpler reader

Take these four bytes in order of increasing address.

| Offset | 0 | 1 | 2 | 3 |
| --- | --- | --- | --- | --- |
| Byte | `01` | `02` | `03` | `04` |
| Big-endian weight | 2²⁴ | 2¹⁶ | 2⁸ | 1 |
| Little-endian weight | 1 | 2⁸ | 2¹⁶ | 2²⁴ |

Big-endian gives `0x01020304`, or 16,909,060. Little-endian gives
`0x04030201`, or 67,305,985. The bytes stay put. What changes is
which byte carries the most weight.

[Hash](../../../stdlib/hash/hash.finch) uses `endian` for big-endian
CRC32, FNV and xxHash digests. Its xxHash loop reads 64-bit
little-endian words at offsets `pos`, `pos + 8`, `pos + 16` and
`pos + 24`. It needs a number at an offset, without creating a
reader, changing a cursor or allocating a four-byte slice.

## Reading through a cursor

[ByteWriter and ByteReader](../../../guide/src/stdlib/binary-and-bignum.md)
already handle both orders. Use them for a sequence of fields.

```finch
import bytes
func main() {
    let w = ByteWriter.empty()
    w.writeU32BE(UInt32(16909060))
    let input = w.toBytes()
    let r = ByteReader.fromBytes(input)
    match r.readU32LE() {
        case let .ok(value) => print(Int(value))
        case .err(_) => print("short")
    }
    print(r.position())
    print(r.readU16BE().isErr)
    print(r.position())
}
```

This printed `67305985`, `4`, `true` and `4`. The failed read left
the position unchanged. Preserve that guarantee.

## Reading and writing at an offset

```finch,ignore
import endian

func main() {
    let frame: [UInt8] = [255, 1, 2, 3, 4]
    guard let word = endian.readU32(frame, at: 1, order: .little) else { return }
    precondition(word == UInt32(67305985))
    let big = endian.encodeU32(word, order: .big)
    precondition(big == [4, 3, 2, 1])
    precondition(endian.readU32(frame, at: 2, order: .big) == nil)
}
```

A prefix can leave the field at an odd offset. Support this on
every platform. No alignment precondition. Use a single `Endian`
enum with `.big` and `.little`. Make order mandatory even on hosts
where all supported CPUs happen to agree.

| Operation on a 32-bit word | Return | Contract |
| --- | --- | --- |
| `endian.readU32(data, at: offset, order: order)` | `UInt32?` | Read exactly four bytes. Other bytes are irrelevant. |
| `endian.encodeU32(value, order: order)` | `[UInt8]` | Four bytes, including leading or trailing zeros. |
| `endian.appendU32(value, to: data, order: order)` | `[UInt8]` | Return the original bytes followed by four more. |
| `endian.writeU32(value, into: data, at: offset, order: order)` | `[UInt8]?` | Return a replacement with only that field overwritten. No growth or partial write. |

Use the same families for `U16`, `U32`, `U64`, `I16`, `I32`, `I64`,
`F32` and `F64`. Omit width-dependent `Int`, single-byte values and
native byte order. Fixed names avoid type-only overloads. Provide
the signed and floating forms through bit-preserving conversions.
Preserve negative zero and NaN payload bits across byte round trips.
Gate the floating forms on tested bit reinterpretation for both widths.
No numeric conversions through decimal text.

**Reject** a read with no `order:` label, or a `UInt64` passed to
`encodeU32`. Require an explicit checked narrowing at the call site.
Bad offsets produce `nil`. Test `offset < 0`, then `offset > count`,
then `width > count - offset`. Computing `offset + width` before
those checks could itself overflow. An invalid overwrite cannot
change the prior value, including through an alias.

### Two callers after migration

Widen the loaded 32-bit word **after** reading it. The [xxHash
tail](../../../stdlib/hash/hash.finch) converts the word to `UInt64` for
its own arithmetic. Rotation and mixing also stay in `hash`.

```finch,ignore
import endian

func tailWord(_ data: [UInt8], at offset: Int) -> UInt64? {
    guard let word = endian.readU32(data, at: offset, order: .little) else {
        return nil
    }
    return .some(UInt64(word))
}

func appendLength(_ n: UInt16, to frame: [UInt8]) -> [UInt8] {
    endian.appendU16(n, to: frame, order: .big)
}
```

TLS can call `appendLength` after verifying its protocol limit.
A decoder reports a truncated TLS length, while a byte reader maps
the same `nil` to `PackError.unexpectedEof(needed, available)`.
The common helper knows neither error vocabulary. Keep network
length validation, variable-width fields and flags local.

## What belongs where

1. `endian` imports only core types. [`bytes.Endian`](../../../stdlib/bytes/bytes.finch)
   is a public alias for [`endian.Endian`](../../../stdlib/endian/endian.finch). Resolve both paths to one declaration, including when both
   modules are imported. Require no new keyword.
2. `bytes` keeps cursor ownership, `seek`, varints, length prefixes,
   packing formats, `BinaryPackable` and hex dumps. Delegate existing
   methods like [`readU32BE`](../../../stdlib/bytes/bytes.finch)
   to the checked operation. Advance only after success. Keep its
   convenient fixed-order names. An append implementation should write
   straight into its destination, avoiding a temporary array per word.
3. Migrate [hash](../../../stdlib/hash/hash.finch),
   [TLS](../../../stdlib/tls/tls.finch),
   [HTTP/2](../../../stdlib/http/http.finch) and the
   [random word reader](../../../stdlib/crypto/crypto.finch).
   Reuse it in [string conversions](string-conversions.md) for UTF-16
   and UTF-32 and in [IP and DNS](ip-and-dns.md) for network fields.
   Keep a 24-bit HTTP/2 length local until a second format needs it.
4. Start in safe Finch. Inline the small operations, then measure
   allocations and throughput on the existing hash vectors. A native
   specialization must agree with the portable implementation on
   unaligned data and every short-buffer failure. It cannot cast
   borrowed bytes to a potentially misaligned integer pointer.

[Go encoding/binary](https://pkg.go.dev/encoding/binary) groups fixed
width operations around byte order. [Rust u32](https://doc.rust-lang.org/std/primitive.u32.html#method.from_le_bytes)
uses fixed-size byte inputs. Finch uses dynamically sized arrays, so
the library checks availability at the requested offset.
[Python struct.unpack_from](https://docs.python.org/3/library/struct.html#struct.unpack_from)
and [.NET BinaryPrimitives](https://learn.microsoft.com/en-us/dotnet/api/system.buffers.binary.binaryprimitives)
show the convenience of reading one field in a larger buffer.

## Acceptance

For every width and order, compare fixed fixtures to an independent
implementation. A writer and reader can have the same bug and still
round-trip. Include all zeroes, high-bit values, signed extremes,
odd offsets, each possible one-byte truncation and offsets near the
maximum `Int`. Verify prefix and suffix bytes survive an overwrite
and a failed read leaves the cursor alone. Run existing hash, TLS,
HTTP/2 and byte library tests in both profiles. Include
[bounded checks](../../kani-regressions.md) for byte positions, valid
shift counts, offset overflow and a value surviving both directions.
