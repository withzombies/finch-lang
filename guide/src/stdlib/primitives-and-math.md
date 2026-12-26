# Primitives & Math

[API reference](../api/index.md) · [`math`](../api/math.md) · [`prelude`](../api/prelude.md)

Finch's primitive types are stack-allocated value types that conform to `Send`. Arithmetic is checked by default, numeric conversions are always explicit, and `import math` supplies checked integer and floating-point math utilities.

> **Guide:** See [Variables, Types, and Control Flow](../basics.md) for an introduction to Finch primitives, literals, and operators.

---

## Primitive Types

| Type | Representation | Default |
| --- | --- | --- |
| `Bool` | `true` or `false` | `false` |
| `Int` and `UInt` | Signed and unsigned 64-bit integers | `0` |
| `Int8`, `Int16`, `Int32`, `Int64` | Signed integers with the indicated bit width | `0` |
| `UInt8`, `UInt16`, `UInt32`, `UInt64` | Unsigned integers with the indicated bit width | `0` |
| `Float64` | IEEE 754 binary64 | `0.0` |
| `Void` | The unit value `()` | — |

All these types support `Equatable`, `Debug` and `Send`. The remaining
traits depend on the operation.

- **Ordering.** `Bool`, integers and `Float64` implement `Comparable`. `false` comes before `true`.
- **Dictionary keys and sets.** Every type above except `Float64` is `Hashable`.
- **Text and codecs.** Every type above except `Void` implements `Display`, `Encode` and `Decode`.

### Numeric Ranges

Use `.min` and `.max` on an integer type to get its lower and upper bounds.
These read-only constants have the named type, even inside a default argument.
All three supported targets use 64 bits for `Int` and `UInt`.

```finch
let lastPort = UInt16.max

func fitsPort(_ n: Int) -> Bool {
    n >= 0 && n <= Int(lastPort)
}

func main() {
    precondition(fitsPort(65_535) && !fitsPort(65_536))
    precondition(Int.max == 0x7FFF_FFFF_FFFF_FFFF)
    precondition(UInt64.min == 0)
    precondition(Int8.min == -128)
}
```

**Reject** `let n: Int = UInt16.max`. The constant has type `UInt16`.
Use `Int(UInt16.max)` to convert it explicitly.

| Type | Minimum | Maximum |
| :--- | :--- | :--- |
| `Int8` | `-0x80` | `0x7F` |
| `Int16` | `-0x8000` | `0x7FFF` |
| `Int32` | `-0x8000_0000` | `0x7FFF_FFFF` |
| `Int` / `Int64` | `-0x8000_0000_0000_0000` | `0x7FFF_FFFF_FFFF_FFFF` |
| `UInt8` | `0` | `0xFF` |
| `UInt16` | `0` | `0xFFFF` |
| `UInt32` | `0` | `0xFFFF_FFFF` |
| `UInt` / `UInt64` | `0` | `0xFFFF_FFFF_FFFF_FFFF` |

---

## Checked vs. Wrapping Arithmetic

Standard operators (`+`, `-`, `*`, `/`, `%`, unary `-`) are **checked**: signed/unsigned overflow and division or remainder by zero trap immediately rather than silently wrapping.

When two's-complement wrap-around is explicitly intended (such as hashing, checksums, or ring-buffer indices), use the wrapping operators:

| Operator | Meaning |
| :--- | :--- |
| `&+` | Wrapping addition |
| `&-` | Wrapping subtraction |
| `&*` | Wrapping multiplication |

```finch
let byte: UInt8 = 250
let wrapped: UInt8 = byte &+ 10  // 4
```

### Integer Methods

Every integer type (`Int`, `Int8`..`Int64`, `UInt`, `UInt8`..`UInt64`) exposes checked, saturating, and ordering methods. All of them are **audited exit-safe** (valid inside `onExit` and `Drop.drop()`):

| Method | Signature | Behavior |
| :--- | :--- | :--- |
| `checkedAdd` | `func checkedAdd(_ other: Self) -> Self?` | Returns `.some(self + other)` or `nil` on overflow. |
| `checkedSubtract` | `func checkedSubtract(_ other: Self) -> Self?` | Returns `.some(self - other)` or `nil` on overflow/underflow. |
| `checkedMultiply` | `func checkedMultiply(_ other: Self) -> Self?` | Returns `.some(self * other)` or `nil` on overflow. |
| `checkedDivide` | `func checkedDivide(_ other: Self) -> Self?` | Returns `.some(self / other)` or `nil` on division by zero or `MIN / -1`. |
| `saturatingAdd` | `func saturatingAdd(_ other: Self) -> Self` | Adds, clamping to `[MIN, MAX]`. |
| `saturatingSubtract` | `func saturatingSubtract(_ other: Self) -> Self` | Subtracts, clamping to `[MIN, MAX]`. |
| `saturatingMultiply` | `func saturatingMultiply(_ other: Self) -> Self` | Multiplies, clamping to `[MIN, MAX]`. |
| `saturatingNegate` | `func saturatingNegate() -> Self` | Signed integers only. Maps the minimum to the maximum. |
| `saturatingAbs` | `func saturatingAbs() -> Self` | Signed integers only. Clamps the magnitude of the minimum. |
| `saturatingDivide` | `func saturatingDivide(_ other: Self) -> Self` | Truncates toward zero and clamps overflow. A zero divisor still traps. |
| `saturatingPow` | `func saturatingPow(exponent: UInt) -> Self` | Clamps each power at the integer limits. Exponent zero gives one. |
| `abs` | `func abs() -> Self` | Absolute value (traps on signed `MIN`). |
| `min` | `func min(_ other: Self) -> Self` | Smaller of `self` and `other`. |
| `max` | `func max(_ other: Self) -> Self` | Larger of `self` and `other`. |
| `clamped` | `func clamped(to range: ClosedRange<Self>) -> Self` | Clamps `self` into `range`. |

```finch
let bounded = 150.clamped(to: 0...100)       // 100
let safeSum = 9_000_000_000_000_000_000.checkedAdd(9_000_000_000_000_000_000)
assert(safeSum == nil)
```

---

## Explicit Numeric Conversions

Finch requires an explicit conversion between distinct numeric types. Choose
what should happen when converting an integer that might be out of range.

| Form | Result when converting `300` to `UInt8` | When to use it |
| --- | --- | --- |
| `UInt8(value)` | Traps | The value must fit. A failure means the program broke an invariant. |
| `UInt8(exactly: value)` | `nil` | The value could be outside the range, as with user input. |
| `UInt8(truncatingIfNeeded: value)` | `44` | The low eight bits are the intended answer. |

For example, a port number must fit in a `UInt16`. Splitting that port into
two bytes deliberately keeps only the low eight bits of each shifted value.

```finch
let port: Int = 8080
let small = UInt16(exactly: port)
precondition(small == .some(8080))
precondition(UInt8(exactly: port) == nil)
let high = UInt8(port >> 8)
let low = UInt8(truncatingIfNeeded: port)
precondition(high == 31 && low == 144)
precondition(UInt8(truncatingIfNeeded: -1) == 255)
```

When widening, `truncatingIfNeeded:` extends the sign of a signed input
and fills with zeros for an unsigned input. At equal widths it keeps every
bit. Use this form for a deliberate change of signedness in a binary codec.

`Float64(value)` accepts an integer or a float. An ordinary conversion
from a float to an integer discards the fractional part toward zero, then
traps if the result is out of range. NaN and infinity also trap.

```finch
precondition(Float64(8080) / 100.0 == 80.8)
precondition(Int8(-12.75) == -12)
```

**Reject** `Int()` supplies no value. Both `exactly:` and
`truncatingIfNeeded:` require integer inputs and integer targets.
Consequently `Int(exactly: 1.5)`, `Int(truncatingIfNeeded: 2.5)` and
`Float64(exactly: 2)` fail at compile time.

---

## Ranges (`Range<T>` and `ClosedRange<T>`)

Finch has two range operators. Both produce values that are `Send` when `T` is, and `Iterable` when `T` is an integer type:

| Syntax | Type | Endpoints |
| :--- | :--- | :--- |
| `start..<end` | `Range<T>` | Half-open: includes `start`, excludes `end`. Empty when `start >= end`. |
| `start...end` | `ClosedRange<T>` | Closed: includes both `start` and `end`. |

`lowerBound` and `upperBound` read the endpoints back. `contains(_:)` takes any `Comparable` element. Ranges of integers also have `isEmpty`. See [ranges at integer limits](ranges.md#ranges-at-integer-limits).

Ranges are used with `for` loops, [`Array.slice(_:)`](collections.md#arrayt-t), [`String.slice(utf8:)`](strings.md#checked-utf-8-slicing), and `Int.clamped(to:)`:

```finch
var sum = 0
for n in 1...5 {
    sum += n
}
assert(sum == 15)
```

---

## Checked Math & Numeric Utilities (`import math`)

If a buffer needs a power-of-two capacity, round up to fit the requested
number of items. An exact fit stays unchanged.

```finch
import math

func main() {
    precondition(math.nextPowerOfTwo(17) == 32)
    precondition(math.nextPowerOfTwo(32) == 32)
}
```

The `math` module provides checked integer, Euclidean, power-of-two, aggregation, and floating-point helpers.

### `MathError`

```finch
pub enum MathError: Equatable, Debug {
    case divisionByZero
    case negativeExponent(Int)
    case invalidRange
    case overflow
}
```

- **`Send`**: Derived `Send`.

### Integer & Number-Theoretic Functions

| Function | Signature | Description |
| :--- | :--- | :--- |
| `abs` | `pub func abs(_ value: Int) -> Int` | Absolute value. Traps for `Int.min`. |
| `signum` | `pub func signum(_ value: Int) -> Int` | Returns `-1`, `0`, or `1`. |
| `min` | `pub func min(_ lhs: Int, _ rhs: Int) -> Int` | Smaller of `lhs` and `rhs`. |
| `max` | `pub func max(_ lhs: Int, _ rhs: Int) -> Int` | Larger of `lhs` and `rhs`. |
| `clamp` | `pub func clamp(_ value: Int, min low: Int, max high: Int) -> Int` | Clamps `value` to `[low, high]` (requires `low <= high`). |
| `checkedClamp` | `pub func checkedClamp(_ value: Int, min low: Int, max high: Int) -> Result<Int, MathError>` | Clamps `value` to `[low, high]`, returning `.err(.invalidRange)` if `low > high`. |
| `gcd` | `pub func gcd(_ lhs: Int, _ rhs: Int) -> Int` | Non-negative greatest common divisor of `lhs` and `rhs`. |
| `lcm` | `pub func lcm(_ lhs: Int, _ rhs: Int) -> Int` | Non-negative least common multiple (`0` if either input is `0`). |
| `checkedPow` | `pub func checkedPow(_ base: Int, exp: Int) -> Result<Int, MathError>` | Exponentiation by squaring; returns `.err(.negativeExponent(exp))` if `exp < 0` or `.err(.overflow)` on overflow. |
| `divFloor` | `pub func divFloor(_ lhs: Int, by rhs: Int) -> Result<Int, MathError>` | Quotient rounded toward negative infinity. |
| `modFloor` | `pub func modFloor(_ lhs: Int, by rhs: Int) -> Result<Int, MathError>` | Zero or a remainder of the divisor's sign. |
| `divModFloor` | `pub func divModFloor(_ lhs: Int, by rhs: Int) -> Result<(Int, Int), MathError>` | Floor quotient and remainder together. |
| `divEuclid` | `pub func divEuclid(_ lhs: Int, by rhs: Int) -> Result<Int, MathError>` | Euclidean quotient where the remainder is always in `0..<abs(rhs)`. Returns `.err(.divisionByZero)` if `rhs == 0`. |
| `remEuclid` | `pub func remEuclid(_ lhs: Int, by rhs: Int) -> Result<Int, MathError>` | Non-negative Euclidean remainder in `0..<abs(rhs)`. Returns `.err(.divisionByZero)` if `rhs == 0`. |
| `isEven` | `pub func isEven(_ value: Int) -> Bool` | Returns `true` when `value % 2 == 0`. |
| `isOdd` | `pub func isOdd(_ value: Int) -> Bool` | Returns `true` when `value % 2 != 0`. |
| `isPowerOfTwo` | `pub func isPowerOfTwo(_ value: Int) -> Bool` | Returns `true` when `value > 0` and `value` is an exact power of 2. |
| `nextPowerOfTwo` | `pub func nextPowerOfTwo(_ value: Int) -> Int` | Smallest power of two `>= value` (returns `1` for `value <= 1`). |
| `midpoint` | `pub func midpoint(_ lhs: Int, _ rhs: Int) -> Int` | Midpoint rounded toward zero, even when the sum would overflow. |
| `sumInts` | `pub func sumInts(_ values: [Int]) -> Int` | Sum of all elements in `values` (`0` for empty array). |
| `productInts` | `pub func productInts(_ values: [Int]) -> Int` | Product of all elements in `values` (`1` for empty array). |

### Working near the integer limits

`midpoint` computes the average without requiring the sum to fit in an
`Int`. It rounds a fractional result toward zero. Use `gcd` directly on
signed inputs. Taking `abs(Int.min)` first would overflow even when the
greatest common divisor is small.

```finch
import math

func main() {
    precondition(math.midpoint(Int.max, Int.max) == Int.max)
    precondition(math.midpoint(Int.min, Int.max) == 0)
    precondition(math.midpoint(-4, 1) == -1)
    precondition(math.gcd(Int.min, 6) == 2)
    precondition(math.gcd(0, 0) == 0)
    precondition(math.lcm(12, 18) == 36)
}
```

`gcd` and `lcm` trap if the nonnegative answer exceeds `Int.max`.
For example, `gcd(Int.min, 0)` would need to return 2⁶³.

### Splitting a signed interval

Use floor division to find a day and the second within that day. The
instant one second before midnight falls on the previous day.

```finch
import math
func main() {
    precondition(math.divModFloor(-1, by: 86400) == .ok((-1, 86399)))
    precondition(math.divModFloor(7, by: -3) == .ok((-3, -2)))
    precondition(math.remEuclid(7, by: -3) == .ok(1))
    precondition(math.divEuclid(-7, by: 4) == .ok(-2))
    precondition(math.remEuclid(-7, by: 4) == .ok(1))
    precondition(7 / -3 == -2 && 7 % -3 == 1)
}
```

A zero divisor gives `.err(.divisionByZero)` in these math functions.
Dividing the minimum integer by `-1` gives `.err(.overflow)` for a
quotient or pair. The remainder alone is representable, so both
`modFloor` and `remEuclid` give `.ok(0)`.

**Reject** a missing divisor label. Write `math.divModFloor(7, by: 3)`
to get `.ok((2, 1))`.

```finch,compile_fail
import math
let _ = math.divModFloor(7, 3)
```

### Wrapping a clock and clamping a channel

`Modulus.of(m)` returns an immutable modulus for a positive `Int`, or
`nil` for zero and negative inputs. Each result lies in `0..<m`.
Multiplication and exponentiation work even when the unreduced product
would overflow. For modulus one every result is zero, including a power
with exponent zero. These methods are intended for clocks and counters.
Use the cryptography library for secret-key operations.

```finch
import math
func main() {
    guard let clock = math.Modulus.of(24) else { return }
    precondition(clock.reduce(-1) == 23)
    precondition(clock.add(23, 3) == 2)
    precondition(clock.subtract(1, 4) == 21)
    precondition(clock.multiply(11, 18) == 6)
    precondition(clock.pow(2, exponent: 3) == 8)
    let low: Int8 = -128
    precondition(low.saturatingDivide(-1) == 127)
    precondition(UInt8(200).saturatingPow(exponent: 2) == 255)
}
```

**Reject** a negative exponent. `saturatingPow` takes a `UInt`, so the
exponent must be zero or greater. Saturation only applies to the result.

```finch,compile_fail
let _ = 2.saturatingPow(exponent: -1)
```

**Reject** negation on an unsigned integer. If the value can be negative,
choose a signed type such as `Int16` before negating it.

```finch,compile_fail
let _ = UInt8(2).saturatingNegate()
```

### Floating-Point Functions

| Function | Signature | Description |
| :--- | :--- | :--- |
| `absFloat` | `pub func absFloat(_ value: Float64) -> Float64` | Clears the sign bit. Both signed zeros become positive zero. |
| `minFloat` | `pub func minFloat(_ lhs: Float64, _ rhs: Float64) -> Float64` | Smaller of `lhs` and `rhs`. |
| `maxFloat` | `pub func maxFloat(_ lhs: Float64, _ rhs: Float64) -> Float64` | Larger of `lhs` and `rhs`. |
| `clampFloat` | `pub func clampFloat(_ value: Float64, min low: Float64, max high: Float64) -> Float64` | Clamps `value` to `[low, high]`. |
| `approxEqual` | `pub func approxEqual(_ lhs: Float64, _ rhs: Float64, epsilon: Float64) -> Bool` | Returns `true` when `absFloat(lhs - rhs) <= epsilon`. |

#### Comparing floating-point values

Use `==` for exact numeric equality. A calculation can round at each
step, so use `math.approxEqual` when a small difference is acceptable.
Choose `epsilon` in the same units as the values. For example, if you
measure lengths in meters, `0.001` allows a difference of one millimeter.
That limit includes the endpoints and stays fixed as the lengths grow.

```finch
import math

func main() {
    let sum = 0.1 + 0.2
    precondition(sum != 0.3)
    precondition(math.approxEqual(sum, 0.3, epsilon: 1e-12))
    precondition(math.approxEqual(2.0, 2.125, epsilon: 0.125))
    precondition(!math.approxEqual(2.0, 2.25, epsilon: 0.125))
}
```

Use `isNaN` to detect a NaN. It compares unequal even to itself.
Use `==` to compare infinities. Subtracting two equal infinities produces
NaN, so `approxEqual` returns `false` for that pair.

Positive and negative zero compare equal. When the sign of zero or the
payload of a NaN matters, compare `toBits()` instead. The
[`Float32` wrapper](binary-and-bignum.md#floating-point-fields) compares
its stored bits by default. Call `toFloat64()` for a numeric comparison.

```finch
import endian

func main() {
    let minus = Float32.fromBits(0x8000_0000)
    let plus = Float32.fromBits(0)
    precondition(minus != plus)
    precondition(minus.toFloat64() == plus.toFloat64())
    precondition(minus.toFloat64().toBits() != plus.toFloat64().toBits())
}
```
