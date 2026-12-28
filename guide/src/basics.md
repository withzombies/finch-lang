# Variables, Types, and Control Flow

Finch is statically typed with local type inference. You declare explicit types on function signatures and type fields, and let the compiler infer types inside function bodies.

## Bindings: `let` and `var`

Prefer `let` for values that do not change. Use `var` when a local variable needs to be reassigned:

```finch
func main() {
    let maxRetries = 3
    let serviceName: String = "billing"

    var attempt = 0
    attempt += 1

    print(f"{serviceName}: attempt {attempt} of {maxRetries}")
}
```

The last line prints `billing: attempt 1 of 3`. The next chapter covers
[`print` and f-strings](printing-and-formatting.md), including how to pad
numbers and inspect the values of variables.

Trying to reassign a `let` binding is a compile-time error. Finch separates statements by newlines (semicolons `;` are optional for putting two short statements on one line), and automatically continues expressions across lines inside `(...)`, `[...]`, after binary operators, commas, `:`, `->`, `=>`, or before leading `.` / `?.` method chains.

Use `_` to discard a value intentionally:

```finch
# func computeTemporaryChecksum() -> Int { 42 }
# func demo() {
let _ = computeTemporaryChecksum()
# }
```

## Primitive types and arithmetic

Finch provides fixed-width numeric types, booleans, and `Void` (written `()`):

| Type | Meaning |
| --- | --- |
| `Int` | Default 64-bit signed integer |
| `Int8`, `Int16`, `Int32`, `Int64` | Explicit-width signed integers |
| `UInt` | Default 64-bit unsigned integer |
| `UInt8`, `UInt16`, `UInt32`, `UInt64` | Explicit-width unsigned integers |
| `Float64` | 64-bit IEEE 754 floating-point number |
| `Bool` | `true` or `false` |
| `Void` | Empty unit value `()` |

Each integer type has [`.min` and `.max` constants](stdlib/primitives-and-math.md#numeric-ranges).
An alias preserves its underlying type and both limits.

```finch
typealias UserId = UInt64
let last: UserId = UserId.max
func main() {
    precondition(last == 0xFFFF_FFFF_FFFF_FFFF)
    precondition(UserId.min == 0)
}
```

**Reject** `let n: Int = UserId.max` because an unsigned limit still has
type `UInt64`. An implicit conversion could lose the high bit.

Use `Int.max` for the largest `Int`, `UInt8.max` for the largest byte, and
`Int(UInt8.max)` to express that byte limit as an `Int`. Types that have the same
width, such as `Int` and `Int64`, still need an explicit conversion.

Numeric literals support `_` separators for readability and `0x` (hex), `0b` (binary), and `0o` (octal) prefixes:

```finch
let budget = 1_000_000
let mask: UInt8 = 0b1101_0010
let colorHex: UInt32 = 0xFE_82_44
let permissions: UInt16 = 0o755
let ratio: Float64 = 0.75
```

### Explicit conversions

Finch never performs silent numeric widening or narrowing. Mixing different numeric types in an expression is rejected at compile time so precision loss and sign bugs cannot slip in unnoticed:

```finch,compile_fail
let count: Int = 10
let offset: Int32 = 4

// Compile-time error: cannot add `Int` and `Int32` implicitly
let bad = count + offset
```

Explicit conversion makes the intent clear:

```finch
let count: Int = 10
let offset: Int32 = 4
let total = count + Int(offset)
assert(total == 14)
```

### Checked vs. wrapping arithmetic

Ordinary integer arithmetic (`+`, `-`, `*`, `/`, `%` and their compound
assignments) is **checked**. Signed or unsigned overflow and division or
remainder by zero trap. Both `Int.min / -1` and `Int.min % -1` trap because
the quotient is one larger than `Int.max`. This rule applies at every
signed width. A compound assignment uses the same operation as
the long form. For example, both `s += part` and `s = s + part` concatenate
two strings, and [`items += more`](strings-and-collections.md#joining-and-growing-arrays) adds an array to another.

A trap stops the whole program. The runtime prints the cause and the source
line to standard error first, in debug and release builds:

```text
finch runtime trap: integer overflow at src/main.finch:12:20
```

Division by zero, `value!` on `nil`, a conversion such as `UInt8(256)` and an
array index out of bounds report in the same form.

```finch
var title = "Finch"
title += " guide"
assert(title == "Finch guide")
var price = 5.0
price /= 2.0
assert(price == 2.5)
```

[Constants](actors-locks-and-cleanup.md#what-a-constant-can-hold) and default
arguments have the operators and number conversions of a function body, with
the same results. In a comparison, the left operand gives the literal on
the right its type. An explicit conversion applies after the expression
inside the parentheses has been evaluated.

```finch
let full = UInt8.max == 255
let last = Int8(128 - 1)
let blockSize = 1 << 12
let mask = ~(blockSize - 1)
let isLarge = blockSize >= 4096 && Float64(blockSize) * 1.5 < 8192.0
let low = UInt8(truncatingIfNeeded: 0x1234)

func start(of offset: Int, mask: Int = mask | 0) -> Int { offset & mask }

func main() {
    precondition(full && isLarge)
    precondition(last == Int8.max)
    precondition(low == 0x34)
    precondition(start(of: 5000) == 4096)
    precondition(Int8.min % 3 == -2)
}
```

What would stop a program is an error of the compiler in a constant. **Reject**
this module constant. Finch reports `E0405` at the operation, with its numbers,
because the quotient overflows `Int8`. In a default argument the code is `E0301`.

```finch,compile_fail
let remainder = Int8.min % -1
func main() {
    print(remainder)
}
```

```text
  | remainder overflows `Int8`: the quotient `-128 / -1` is 128
```

As in a function, `&&` and `||` can decide without their right side, so
`count != 0 && total / count > 1` is a constant even if `count` is 0. The right
side still has to be made of constants.

### Floating-point literals

Finch rounds decimal literals to the nearest `Float64`. A tiny magnitude
can round to zero. The sign survives that rounding, even in a default
argument. Both zeros compare equal.

```finch
let tiny = 5e-324
func reading(_ value: Float64 = -1e-999) -> Float64 { value }

func main() {
    precondition(tiny.toBits() == 1)
    precondition(reading() == 0.0)
    precondition(reading().toBits() == 0x8000_0000_0000_0000)
}
```

**Reject** a literal that would round to infinity. Finch reports `E0002`
at the number, including in patterns and default arguments. Arithmetic can
still produce infinity, for example `1.0 / 0.0`.

```finch,compile_fail
func main() {
    print(1e500)
}
```

`Float64` supports `+`, `-`, `*` and `/`. **Reject** the following program
because the remainder operator accepts only integers.

```finch,compile_fail
func main() {
    var price = 5.0
    price %= 2.0
}
```

### Wrapping arithmetic and bitwise operators

Use `&+`, `&-` and `&*` when an integer should wrap at the limit of
its type. This is useful for checksums and ring-buffer indices.

```finch
func mixHash(_ state: UInt64, _ word: UInt64) -> UInt64 {
    let combined = state &+ word
    return combined &* 0x9E37_79B9_7F4A_7C15
}
```

Integer types also support bitwise operators: `&` (AND), `|` (OR), `^` (XOR), `~` (NOT), `<<` (left shift), and `>>` (right shift).
A shift uses only the low bits of its count that select a place in the type. So `1 << 64` is `1`
for an `Int`, and no shift stops the program.

### Assignments with an operator

The arithmetic, wrapping and bitwise operators have an assignment. `a op= b`
means `a = a op b` and evaluates the place on the left once.

| Group | Assignments |
| --- | --- |
| Arithmetic | `+=` `-=` `*=` `/=` `%=` |
| Wrapping | `&+=` `&-=` `&*=` |
| Bits | `&=` `\|=` `^=` `<<=` `>>=` |

```finch
var flags: UInt8 = 0b0001
flags |= 0b0110
flags &= 0b0011
flags <<= 2
assert(flags == 0b1100)

var hash: UInt64 = 0xcbf2_9ce4_8422_2325
hash ^= 97
hash &*= 0x0100_0000_01b3
assert(hash == 0xaf63_dc4c_8601_ec8c)
```

Comparisons and ranges have no assignment, because their result has another
type than their operands. `<=` and `>=` compare.

`&&`, `||` and `??` have none either. They can skip their right side, while
an assignment always evaluates and stores it. Write what happens:

```finch
func asks(_ name: String) -> Bool {
    print(f"asking {name}")
    return true
}

func main() {
    var open = false
    open = open || asks("the door")
    open = open || asks("the window")   // not called
    assert(open)

    var title: String? = nil
    title = .some(title ?? "Finches")
    assert(title == .some("Finches"))
}
```

`title ?? "Finches"` is a `String`, so storing it in a `String?` takes `.some`.
An [entry of a dictionary](strings-and-collections.md#dictionaries-dictionaryk-v--mapk-v--k-v) stores the
plain value: `rooms["den"] = rooms["den"] ?? []`.

**Reject** an operand of another type. The error `E0371` is at `true`:

```finch,compile_fail
func main() {
    var flags = 0b0001
    flags &= true
    print(flags)
}
```

**Reject** an operator that the type does not have. The error `E0331` names
the assignment:

```finch,compile_fail
func main() {
    var ready = true
    ready &= false   // write `ready = ready && false`
    print(ready)
}
```

**Reject** an assignment that could skip its right side. The error `E0107` is
at the operator:

```finch,compile_fail
func main() {
    var title: String? = nil
    title ??= .some("Finches")
    print(title ?? "")
}
```

## Tuples

A tuple groups a few values in order. To use several of them, write a
pattern on the left of `=`. Finch evaluates the right side once and
binds each name to the value in the same position.

```finch
func divideWithRemainder(_ dividend: Int, by divisor: Int) -> (Int, Int) {
    (dividend / divisor, dividend % divisor)
}

func main() {
    let (quotient, remainder) = divideWithRemainder(17, by: 5)
    precondition(quotient == 3 && remainder == 2)
    precondition(quotient * 5 + remainder == 17)

    let (_, seconds) = divideWithRemainder(125, by: 60)
    precondition(seconds == 5)
}
```

Use `_` to discard an element. You can also read a single position
directly, as in `pair.0`. If you keep reaching for both `pair.0` and
`pair.1`, [the linter](testing-formatting-and-editors.md#naming-tuple-elements)
suggests naming the elements at the binding. An optional tuple is taken
apart in a condition, as in [`guard let (key, value) = ...`](enums-and-matching.md#naming-the-parts-of-a-tuple).

Positions start at zero. Each dot selects one element of the current tuple.

```finch
func main() {
    let rows = ((11, 22), (33, 44))
    precondition(rows.1.0 == 33)
}
```

**Reject** `rows.2` because `rows` has only two elements. Finch checks the
entire index, so `rows.4294967296` also fails at compile time. An oversized
index never wraps around to the first element.

Use `var` for names you plan to reassign. A tuple assignment to existing
variables reads all the values on the right before changing either variable.

```finch
func main() {
    var (left, right) = (1, 2)
    (left, right) = (right, left)
    precondition(left == 2 && right == 1)
}
```

A function can return a pair inside a [`Result`](error-handling.md).
Postfix `?` propagates a failure before the tuple pattern runs. If you
handle the error here instead, `.ok((x, y))` matches one payload that
is itself a pair.

```finch
func coordinates() -> Result<(Int, Int), String> {
    .ok((3, 4))
}

func sum(_ value: Result<(Int, Int), String>) -> Int {
    match value {
        case let .ok((x, y)) => x + y
        case .err(_) => 0
    }
}

func main() -> Result<Void, String> {
    let (x, y) = coordinates()?
    precondition(x * x + y * y == 25)
    precondition(sum(coordinates()) == 7)
    precondition(sum(.err("missing")) == 0)
    return .ok(())
}
```

**Reject** `.ok(x, y)`. It asks for two payloads, but `.ok` holds a
single tuple. Keep both pairs of parentheses in the pattern.

```finch,compile_fail
func sum(_ value: Result<(Int, Int), String>) -> Int {
    match value {
        case let .ok(x, y) => x + y
        case .err(_) => 0
    }
}
```

For a public data type whose fields carry domain meaning, prefer a
[named struct](structs-and-classes.md).

## Ranges

Finch has two range operators:

- **Half-open range (`0..<n`)** — includes `0` through `n - 1` (empty when `n <= 0`).
- **Closed range (`0...n`)** — includes both `0` and `n`.

```finch
var sum = 0
for i in 1...5 {
    sum += i
}
assert(sum == 15)

var indices: [Int] = []
for i in 0..<3 {
    indices = indices.appending(i)
}
// indices == [0, 1, 2]
```

## Control flow

### `if`, `else if`, and `else`

Conditions must be `Bool` (Finch does not treat integers or optionals as truthy). Parentheses around the condition are omitted, and braces are always required:

```finch
func classifyLatency(_ ms: Int) -> String {
    if ms < 50 {
        "fast"
    } else if ms < 250 {
        "normal"
    } else {
        "slow"
    }
}
```

### `guard` for early exit

Use `guard` to assert a precondition and return (or `break` / `continue`) early on the failure path. This keeps the happy path unindented:

```finch
func validatePort(_ port: Int) -> Bool {
    guard port >= 1 && port <= 65535 else {
        return false
    }
    return true
}
```

In [Enums, Optionals, and Pattern Matching](enums-and-matching.md), you will see `guard let`, which unwraps optionals with the same flat structure.

### `while` and `for ... in` loops

Use `while` for condition-driven loops and `for ... in` to iterate over ranges, arrays, strings, sets, maps, and streams:

```finch
var remaining = 3
while remaining > 0 {
    print(f"countdown: {remaining}")
    remaining -= 1
}

let names = ["Ada", "Grace", "Lin"]
for name in names {
    if name == "Grace" {
        continue
    }
    print(f"hello {name}")
}
```

`break` exits the innermost loop. Breaking out of a stream loop also
cancels and drains its producer. `continue` skips the rest of the body.
Both `while` and `for` check for [cancellation](stdlib/tasks.md#taskswithcancellation)
before going back for another iteration, including after `continue`.

## Comments

Finch supports three comment styles:

```finch
// Single-line comment

/// Documentation comment attached to the following declaration.
/// Used by `finch-lsp` hover popups and documentation tools.
func square(_ n: Int) -> Int {
    /* Block comments /* can be nested cleanly */ so you can
       comment out larger blocks without syntax errors. */
    n * n
}
```

## Conditional compilation with `#if`

Use `#if` to choose code for the platform you are building for. The
compiler checks only the selected branch. You can combine `os(...)` and
`arch(...)` with `&&`, `||`, and `!`.

```finch
func platformTag() -> String {
    #if os(macOS)
        return "macos-arm64"
    #elseif os(Linux) && arch(arm64)
        return "linux-arm64"
    #elseif os(Linux) && arch(x64)
        return "linux-x64"
    #else
        return "other"
    #endif
}

func main() {
    print(platformTag())
}
```

For example, `finch build --target linux-x64` selects the third branch,
even if you compile on an arm64 Mac. The program prints `linux-x64` when
you run it. Finch also accepts the older spelling `arch(x86_64)`.
`finch fmt` preserves all branches.

**Reject** `arch(riscv64)` because Finch supports only `arm64` and `x64`.

```finch,compile_fail
func main() {
    #if arch(riscv64)
        print("unsupported")
    #endif
}
```

For the full list of primitive operations, ranges, and math helpers, see [Primitives & Math](stdlib/primitives-and-math.md) in the Standard Library Reference.

Next, learn how Finch names functions with ordered argument labels and handles closures in [Functions, Argument Labels, and Closures](functions-and-closures.md).
