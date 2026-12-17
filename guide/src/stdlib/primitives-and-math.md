# Primitives & Math

Finch's primitive types are stack-allocated value types that conform to `Send`. Arithmetic is checked by default, numeric conversions are always explicit, and `import math` supplies checked integer and floating-point math utilities.

> **Guide:** See [Variables, Types, and Control Flow](../basics.md) for an introduction to Finch primitives, literals, and operators.

---

## Primitive Types

| Type | Size / Representation | Default | `Equatable` | `Hashable` | `Comparable` | `Display` | `Debug` | `Encode`/`Decode` | `Send` |
| :--- | :--- | :--- | :---: | :---: | :---: | :---: | :---: | :---: | :---: |
| `Bool` | 1-bit boolean (`true` / `false`) | `false` | Yes | Yes | No | Yes | Yes | Yes | Yes |
| `Int` | Signed 64-bit integer (primary) | `0` | Yes | Yes | Yes | Yes | Yes | Yes | Yes |
| `Int8`, `Int16`, `Int32`, `Int64` | Signed fixed-width integers | `0` | Yes | Yes | Yes | Yes | Yes | Yes | Yes |
| `UInt` | Unsigned 64-bit integer | `0` | Yes | Yes | Yes | Yes | Yes | Yes | Yes |
| `UInt8`, `UInt16`, `UInt32`, `UInt64` | Unsigned fixed-width integers | `0` | Yes | Yes | Yes | Yes | Yes | Yes | Yes |
| `Float64` | IEEE-754 64-bit floating-point | `0.0` | Yes | No | Yes | Yes | Yes | Yes | Yes |
| `Void` | Unit type `()` | — | Yes | Yes | No | No | Yes | No | Yes |

### Numeric Ranges

| Type | Minimum | Maximum |
| :--- | :--- | :--- |
| `Int8` | `-128` | `127` |
| `Int16` | `-32_768` | `32_767` |
| `Int32` | `-2_147_483_648` | `2_147_483_647` |
| `Int` / `Int64` | `-9_223_372_036_854_775_808` | `9_223_372_036_854_775_807` |
| `UInt8` | `0` | `255` |
| `UInt16` | `0` | `65_535` |
| `UInt32` | `0` | `4_294_967_295` |
| `UInt` / `UInt64` | `0` | `18_446_744_073_709_551_615` |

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

Finch never performs implicit widening or narrowing conversions between distinct numeric types. Use explicit type constructors:

| Form | Return Type | Behavior |
| :--- | :--- | :--- |
| `TargetInt(value)` | `TargetInt` | Checked conversion; traps if `value` does not fit in `TargetInt`. |
| `TargetInt(exactly: value)` | `TargetInt?` | Fallible checked conversion; returns `nil` if `value` is out of range. |
| `Float64(value)` | `Float64` | Converts an integer or float to IEEE-754 `Float64`. |

```finch
let port: Int = 8080
let small: UInt16? = UInt16(exactly: port)   // .some(8080)
let tooBig: UInt8? = UInt8(exactly: port)    // nil
let ratio: Float64 = Float64(port) / 100.0   // 80.8
```

---

## Ranges (`Range<T>` and `ClosedRange<T>`)

Finch has two range operators, both producing `Send` (when `T: Send`) and `Iterable` values:

| Syntax | Type | Endpoints |
| :--- | :--- | :--- |
| `start..<end` | `Range<T>` | Half-open: includes `start`, excludes `end`. Empty when `start >= end`. |
| `start...end` | `ClosedRange<T>` | Closed: includes both `start` and `end`. |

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

```finch
import math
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
| `abs` | `pub func abs(_ value: Int) -> Int` | Absolute value of `value`. |
| `signum` | `pub func signum(_ value: Int) -> Int` | Returns `-1`, `0`, or `1`. |
| `min` | `pub func min(_ lhs: Int, _ rhs: Int) -> Int` | Smaller of `lhs` and `rhs`. |
| `max` | `pub func max(_ lhs: Int, _ rhs: Int) -> Int` | Larger of `lhs` and `rhs`. |
| `clamp` | `pub func clamp(_ value: Int, min low: Int, max high: Int) -> Int` | Clamps `value` to `[low, high]` (requires `low <= high`). |
| `checkedClamp` | `pub func checkedClamp(_ value: Int, min low: Int, max high: Int) -> Result<Int, MathError>` | Clamps `value` to `[low, high]`, returning `.err(.invalidRange)` if `low > high`. |
| `gcd` | `pub func gcd(_ lhs: Int, _ rhs: Int) -> Int` | Non-negative greatest common divisor of `lhs` and `rhs`. |
| `lcm` | `pub func lcm(_ lhs: Int, _ rhs: Int) -> Int` | Non-negative least common multiple (`0` if either input is `0`). |
| `checkedPow` | `pub func checkedPow(_ base: Int, exp: Int) -> Result<Int, MathError>` | Exponentiation by squaring; returns `.err(.negativeExponent(exp))` if `exp < 0` or `.err(.overflow)` on overflow. |
| `divEuclid` | `pub func divEuclid(_ lhs: Int, by rhs: Int) -> Result<Int, MathError>` | Euclidean quotient where the remainder is always in `0..<abs(rhs)`. Returns `.err(.divisionByZero)` if `rhs == 0`. |
| `remEuclid` | `pub func remEuclid(_ lhs: Int, by rhs: Int) -> Result<Int, MathError>` | Non-negative Euclidean remainder in `0..<abs(rhs)`. Returns `.err(.divisionByZero)` if `rhs == 0`. |
| `isEven` | `pub func isEven(_ value: Int) -> Bool` | Returns `true` when `value % 2 == 0`. |
| `isOdd` | `pub func isOdd(_ value: Int) -> Bool` | Returns `true` when `value % 2 != 0`. |
| `isPowerOfTwo` | `pub func isPowerOfTwo(_ value: Int) -> Bool` | Returns `true` when `value > 0` and `value` is an exact power of 2. |
| `nextPowerOfTwo` | `pub func nextPowerOfTwo(_ value: Int) -> Int` | Smallest power of two `>= value` (returns `1` for `value <= 1`). |
| `midpoint` | `pub func midpoint(_ lhs: Int, _ rhs: Int) -> Int` | Overflow-safe midpoint between `lhs` and `rhs`. |
| `sumInts` | `pub func sumInts(_ values: [Int]) -> Int` | Sum of all elements in `values` (`0` for empty array). |
| `productInts` | `pub func productInts(_ values: [Int]) -> Int` | Product of all elements in `values` (`1` for empty array). |

### Floating-Point Functions

| Function | Signature | Description |
| :--- | :--- | :--- |
| `absFloat` | `pub func absFloat(_ value: Float64) -> Float64` | Absolute value of a `Float64`. |
| `minFloat` | `pub func minFloat(_ lhs: Float64, _ rhs: Float64) -> Float64` | Smaller of `lhs` and `rhs`. |
| `maxFloat` | `pub func maxFloat(_ lhs: Float64, _ rhs: Float64) -> Float64` | Larger of `lhs` and `rhs`. |
| `clampFloat` | `pub func clampFloat(_ value: Float64, min low: Float64, max high: Float64) -> Float64` | Clamps `value` to `[low, high]`. |
| `approxEqual` | `pub func approxEqual(_ lhs: Float64, _ rhs: Float64, epsilon: Float64) -> Bool` | Returns `true` when `absFloat(lhs - rhs) <= epsilon`. |

```finch
import math

# func demo() -> Result<Void, MathError> {
let q = divEuclid(-7, by: 4)?    // -2
let r = remEuclid(-7, by: 4)?    // 1  (because -2 * 4 + 1 == -7)
let cap = nextPowerOfTwo(100)    // 128
assert(gcd(48, 18) == 6)
assert(approxEqual(0.1 + 0.2, 0.3, epsilon: 0.000001))
# let _ = (q, r, cap)
# return .ok(())
# }
```
