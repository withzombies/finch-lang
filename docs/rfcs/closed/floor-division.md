# RFC — Floor division, modular arithmetic and saturation

**Status** — Implemented. See [splitting a signed interval](../../../guide/src/stdlib/primitives-and-math.md#splitting-a-signed-interval), [modular arithmetic](../../../guide/src/stdlib/primitives-and-math.md#wrapping-a-clock-and-clamping-a-channel) and [saturating integer methods](../../../guide/src/stdlib/primitives-and-math.md#integer-methods). The meanings of `/` and `%` are unchanged.

## One second before midnight

An instant one second before the Unix epoch belongs to day `-1`, at
second `86399`. Taking `-1 / 86400` gives day `0`. The
[calendar](../../../stdlib/datetime/datetime.finch) now uses `math.divModFloor`
to split a timestamp in one operation. Billing periods and grid cells
can use the same function.

```finch,ignore
import math

func splitDay(_ seconds: Int) -> Result<(Int, Int), MathError> {
    math.divModFloor(seconds, by: 86400)
}

func main() {
    match splitDay(-1) {
        case let .ok(pair) => print(f"{pair.0} {pair.1}")
        case .err(_) => print("bad divisor")
    }
}
```

The output is `-1 86399`. Call `math.divFloor` for the day alone and
`math.modFloor` for the second alone. Each returns `Result<Int, MathError>`
and takes the same `(_ a: Int, by b: Int)` arguments. Keep the functions in
`import math`, with the same call labels as `divEuclid` and `remEuclid`.
The prelude needs no changes.

## Three useful ways to split an integer

Each cell contains `(quotient, remainder)`. In mathematical integers,
`a = b × quotient + remainder`, with `|remainder| < |b|`.

| a | b | `/` and `%`, toward zero | Floor, toward negative infinity | Euclidean, nonnegative remainder |
| ---: | ---: | --- | --- | --- |
| 7 | 3 | (2, 1) | (2, 1) | (2, 1) |
| -7 | 3 | (-2, -1) | (-3, 2) | (-3, 2) |
| 7 | -3 | (-2, 1) | **(-3, -2)** | (-2, 1) |
| -7 | -3 | (2, -1) | **(2, -1)** | (3, 2) |

A nonzero floor remainder has the divisor’s sign. A nonzero truncating
remainder has the dividend’s sign. For positive divisors, Euclidean
and floor division agree. The calendar uses only positive units.
The public operation also handles negative divisors.

This prints `-2`, `-1`, `-3`, `-2` and `1`, in order.

```finch
import math
func main() {
    print(-7 / 3)
    print(-7 % 3)
    print(math.divEuclid(-7, by: 3).unwrapOr(99))
    print(math.divEuclid(7, by: -3).unwrapOr(99))
    print(math.remEuclid(7, by: -3).unwrapOr(99))
}
```

[Python’s integer operators](https://docs.python.org/3/reference/expressions.html#binary-arithmetic-operations)
give the floor pair. [Java Math](https://docs.oracle.com/en/java/javase/21/docs/api/java.base/java/lang/Math.html#floorDiv(long,long))
and [Kotlin](https://kotlinlang.org/api/core/kotlin-stdlib/kotlin/floor-div.html)
give the operation a name. [Rust’s Euclidean integer methods](https://doc.rust-lang.org/std/primitive.i64.html#method.div_euclid)
explain the other convention. Retain all three meanings explicitly.
Finch’s [BigInt](../../../stdlib/bignum/bignum.finch) already distinguishes
truncating and Euclidean pairs. A corresponding `floorDivRem` can
reuse the same correction when big integers need it.

## Computing the floor pair

The [math module](../../../stdlib/core/math.finch) implements `divFloor` by
returning the first component of `divModFloor`. In the adjustment branch the truncated quotient has room
to decrease. The remainder and the divisor have opposite signs, so
their sum fits. No absolute value or reconstructed product is needed.

```finch
import math

func divModFloor(_ a: Int, by b: Int) -> Result<(Int, Int), MathError> {
    if b == 0 { return .err(.divisionByZero) }
    guard let q = a.checkedDivide(b) else { return .err(.overflow) }
    let r = a % b
    if r != 0 && ((r < 0) != (b < 0)) {
        return .ok((q - 1, r + b))
    }
    return .ok((q, r))
}

func modFloor(_ a: Int, by b: Int) -> Result<Int, MathError> {
    if b == -1 { return .ok(0) }
    let pair = divModFloor(a, by: b)?
    return .ok(pair.1)
}

func main() {
    let result = divModFloor(7, by: -3)
    match result {
        case let .ok(pair) => {
            precondition(pair.0 == -3)
            precondition(pair.1 == -2)
        }
        case .err(_) => precondition(false)
    }
    precondition(modFloor(-1, by: 86400).unwrapOr(0) == 86399)
    precondition(modFloor(7, by: 0).isErr)
}
```

**Reject** a call with a missing `by:` label. The diagnostic should
name the second argument. A divisor that evaluates to zero is valid
source and returns `.err(.divisionByZero)`. For the minimum `Int` divided
by `-1`, the quotient and the pair return `.err(.overflow)`. A remainder
alone is representable and returns `.ok(0)`.

## Two Euclidean remainder regressions

Both calls below previously stopped a native process in debug and release on
macOS arm64. Here `min` means `-9223372036854775807 - 1`. The
[remainder code](../../../stdlib/core/math.finch) handles both cases without
taking the absolute value of the smallest signed integer.

| Call | Expected | Change |
| --- | --- | --- |
| `math.remEuclid(min, by: -1)` | `.ok(0)` | Handle `-1` before executing `%`. |
| `math.remEuclid(-1, by: min)` | `.ok(9223372036854775807)` | For a negative remainder use `r - b` when `b < 0` and `r + b` otherwise. |

The calendar uses the pair for epoch seconds, milliseconds, month
arithmetic and nanosecond carries. The weekday calculation only needs
the remainder. All these divisors are positive constants.

## Modular arithmetic for clocks and counters

A clock wraps at 24. An eight-bit register wraps at 256. A volume
slider stops at 255. The distinction belongs in the operation.

| Intent | Spelling | Example |
| --- | --- | --- |
| Check the ordinary sum | `a + b` or `a.checkedAdd(b)` | Trap or get `nil` if it does not fit |
| Wrap at the integer width | `a &+ b`, `a &- b`, `a &* b` | `UInt8(240) &+ UInt8(30)` gives 14 |
| Wrap at a chosen modulus | `clock.add(23, 3)` | With modulus 24, get 2 |
| Clamp to the type’s limits | `a.saturatingAdd(b)` | `UInt8(240).saturatingAdd(30)` gives 255 |

Validate a positive modulus once. The following program
prints `23`, `2`, `21`, `6` and `8`.

```finch,ignore
import math

func main() {
    guard let clock = Modulus.of(24) else { return }
    print(clock.reduce(-1))
    print(clock.add(23, 3))
    print(clock.subtract(1, 4))
    print(clock.multiply(11, 18))
    print(clock.pow(2, exponent: UInt(3)))
}
```

`Modulus` is an immutable struct with a private `Int` and no public
unchecked initializer. `Modulus.of(_:)` returns `Modulus?`. Each
operand may be any `Int` and every result lies in `0..<m`. Reject
zero or negative moduli by returning `nil`. Modulus one is useful in
generic code and always produces zero, including for exponent zero.
Otherwise `pow(x, exponent: 0)` returns one, including `x == 0`.
Use `UInt` for the exponent. Division is absent because a divisor
can lack an inverse. Keep the existing [big integer modular
operations](../../../stdlib/bignum/bignum.finch).

`(a * b) % m` can overflow before reduction. Even wrapping multiplication
followed by reduction can give the wrong answer. With `m = 7`, the
square of `Int`'s largest value has residue zero, while its wrapped
square is one. For a portable fallback, reduce once and then double
and add. The following runs in Finch today. Only the private function
that receives already reduced inputs can assume `0 <= a,b < m`.

```finch
func addResidues(_ a: Int, _ b: Int, modulus m: Int) -> Int {
    let gap = m - b
    if a >= gap { return a - gap }
    return a + b
}

func multiplyModulo(_ a: Int, _ b: Int, modulus m: Int) -> Int {
    precondition(m > 0)
    var x = a % m
    var y = b % m
    if x < 0 { x += m }
    if y < 0 { y += m }
    var result = 0
    while y > 0 {
        if y % 2 == 1 {
            result = addResidues(result, x, modulus: m)
        }
        y = y / 2
        x = addResidues(x, x, modulus: m)
    }
    return result
}

func main() {
    let maximum = 9223372036854775807
    precondition(multiplyModulo(maximum, maximum, modulus: 7) == 0)
    precondition(multiplyModulo(-1, 2, modulus: 24) == 22)
    precondition(multiplyModulo(-1, -1, modulus: 1) == 0)
}
```

Subtract residues with `a - b` when `a >= b`, otherwise `m - (b - a)`.
Build exponentiation by squaring on this multiply. A widened native
implementation must agree with the fallback on every target. These
operations have data-dependent control flow. Keep secret-key arithmetic
in the cryptography library.

## Saturating operations

[Add, subtract and multiply](../../../guide/src/stdlib/primitives-and-math.md#integer-methods)
already clamp on every fixed-width integer. This code printed `14`,
`255`, `255`, `0` and `true` in both profiles.

```finch
func main() {
    let channel: UInt8 = 240
    let delta: UInt8 = 30
    print(Int(channel &+ delta))
    print(Int(channel.saturatingAdd(delta)))
    print(Int(channel.saturatingMultiply(2)))
    print(Int(channel.saturatingSubtract(250)))
    print(channel.checkedAdd(delta).isNone)
}
```

Complete that same family on concrete integer types. Keep
the return type the receiver’s width. A result at a limit can come
from a perfectly exact operation, so callers that need to detect
overflow should use a checked operation.

| Method | Availability and behavior |
| --- | --- |
| `x.saturatingNegate()` | Signed only. The minimum maps to the maximum. |
| `x.saturatingAbs()` | Signed only. Magnitude with the same minimum rule. |
| `x.saturatingDivide(y)` | Truncate toward zero. Signed minimum divided by `-1` yields maximum. Zero still traps like `/`. Use `checkedDivide` when zero is possible. |
| `x.saturatingPow(exponent: n)` | Unsigned exponent. Clamp the mathematical power at the signed or unsigned limits. An odd power of a negative value can hit the minimum. Exponent zero gives one. |

For example, `Int8(-100).saturatingMultiply(2)` yields `-128` and
`UInt8(200).saturatingPow(exponent: 2)` yields `255`. Reject a negative
exponent at the call site and reject `saturatingNegate` on unsigned
receivers. No new operators. Use the existing primitive method dispatch
and ensure constant folding and native lowering agree. Leave floor
division fallible, with the distinct zero and overflow cases above.

## Verification

The standalone implementation matched Python on 36 input pairs in both
native profiles, using every pair from `min, -7, -1, 0, 7, max`. The oracle
checks zero and representability before comparing a quotient. Test exact
multiples, one unit either side of midnight and January, and a negative
nanosecond at the epoch. Check the identity in wider arithmetic because
the intermediate product can overflow even when both outputs fit.

The multiplication example also matched Python’s arbitrary precision
integers for all 144 combinations of those operands and moduli 1, 7, 24
and the maximum Int. Exhaust all 8-bit saturating operations against
wider results with explicit clamping. Include MIN times -1, negative odd
powers, 0/0, and maximum plus zero. The [signed channel example](../../../guide/src/stdlib/primitives-and-math.md#wrapping-a-clock-and-clamping-a-channel)
now writes the minimum directly as `let low: Int8 = -128`.

The [Kani checks](../../kani-regressions.md) exhaust small signed pairs and
exercise both full-width traps. [Native tests](../../../stdlib/core/math.finch)
cover both regressions and compare signed and unsigned byte operations
with wider arithmetic.
