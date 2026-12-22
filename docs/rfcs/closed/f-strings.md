# RFC — Python-style f-strings for Finch

**Status** — Implemented. F-strings are now the only way to put a value
inside text. [One string interpolation](one-string-interpolation.md) removed
`"\(value)"`, which this document shows only as earlier code. See [Formatting with f-strings](../../../guide/src/strings-and-collections.md#formatting-with-f-strings)
and [Debug](../../../guide/src/stdlib/prelude.md#debug).

## Summary

Put the value and its formatting together. Use `f"{name:<10}"` to
left-align a name, `f"{cost:,.2f}"` for a number with two decimal
places and `f"{point=}"` to see a variable’s name and debug value.

This is one line of a report and one line of debugging.

```finch
func main() {
    let name = "fetch"
    let count = 1234567
    let cost = 1234.5
    let rate = 0.875
    let retries = 2

    print(f"|{name:<10}|{count:,d}|{cost:>12,.2f}|{rate:.1%}|")
    print(f"{retries=}")
}
```

```text
|fetch     |1,234,567|    1,234.50|87.5%|
retries=2
```

Read `{cost:>12,.2f}` from left to right. Format `cost`, align it
to the right (`>`), reserve at least 12 characters, group thousands
with a comma and show exactly two digits after the decimal point
(`.2f`). The width includes the comma and decimal point.

The design follows [Python’s f-strings](https://docs.python.org/3/reference/lexical_analysis.html#f-strings)
and a subset of its [format specification](https://docs.python.org/3/library/string.html#format-specification-mini-language).
Inside the braces you write Finch expressions. The compiler checks
the format against the type of the value.

| What you want | Example | What controls the result |
| --- | --- | --- |
| [Line up text](#line-up-text) | `f"{name:>12}"` | Minimum width, fill and alignment |
| [Format a number](#format-a-number) | `f"{mask:#06x}"` | Base, sign, prefix, grouping and precision |
| [Inspect a value](#inspect-a-value) | `f"{point!r}"` | Finch’s `Debug` trait |
| [Print the expression too](#print-the-expression-too) | `f"{cost=:.2f}"` | The expression’s source text and its formatted value |
| [Let the caller choose the width](#dynamic-width-and-precision) | `f"{cost:{width}.{digits}f}"` | Ordinary `Int` expressions |

## Line up text

### A row from the web archiver

The [trace waterfall](../../../examples/web_archiver/src/logger.finch)
prints a label, a bar, a duration with its unit and a span ID. The
duration column is eight characters wide **including the unit**.
Here is the former padding expression and the field used after
combining the number and unit as `elapsed`.

| Before | With an f-string |
| --- | --- |
| `\(fmt.padLeft("\(row.durationUnit)\(unitLabel)", width: 8))` | `{elapsed:>8}` |

Here is a complete, smaller version of the earlier code with the
intermediate strings named so you can see how the columns fit. It no
longer compiles.

```finch,ignore
import fmt

func main() {
    let label = "fetch"
    let bar = "####"
    let duration = 42
    let unit = "ms"
    let id = "a1b2c3d4"
    let name = fmt.padRight(label, width: 12)
    let elapsed = fmt.padLeft("\(duration)\(unit)", width: 8)
    print("\(name) │\(bar)│ \(elapsed)  \(id)")
}
```

The row itself now shows the width of each column.

```finch
func main() {
    let label = "fetch"
    let bar = "####"
    let duration = 42
    let unit = "ms"
    let id = "a1b2c3d4"
    let elapsed = f"{duration}{unit}"
    print(f"{label:<12} │{bar}│ {elapsed:>8}  {id}")
}
```

Both produce the same line.

```text
fetch        │####│     42ms  a1b2c3d4
```

Writing `{duration:>8}{unit}` would reserve eight characters for
`42` and then add `ms` outside the column. Grouping the number and
unit first keeps the bar and ID in place when the unit changes.

### Width is a minimum

For `let name = "fetch"`, each `·` in the output column represents a space.

| Finch | Output | Rule |
| --- | --- | --- |
| `f"{name:<10}"` | `fetch·····` | Pad on the right. Text defaults to this alignment. |
| `f"{name:>10}"` | `·····fetch` | Pad on the left. Numbers default to this alignment. |
| `f"{name:.^10}"` | `..fetch...` | Center with dots. Put the odd extra dot on the right. |
| `f"{name:3}"` | `fetch` | A short width keeps the whole value. |
| `f"{name:>8.3s}"` | `·····fet` | Take at most three characters, then align. |

A character here means one [extended grapheme cluster](../../../guide/src/strings-and-collections.md#grapheme-clusters-scalars-and-utf-8-bytes).
Use the same unit for width, text precision and the single fill
character. For example, `f"{name:_<8}"` yields `fetch___`. A fill
is followed by an alignment symbol. The default fill is a space.

Clipping keeps a combining accent attached to its letter
and keeps the emoji together.

```finch
func main() {
    let label = "e\u{301}👩🏽‍💻!"
    precondition(label.count == 3)
    precondition(f"{label:>4.2s}" == "  e\u{301}👩🏽‍💻")
}
```

Keep [`fmt.column`](../../../stdlib/fmt/fmt.finch) for an exact
width with an ellipsis. The real archiver still needs that behavior
for long labels. Keep [`term`](../../../guide/src/stdlib/term.md#ansi-aware-layout--bars)
for text with ANSI styling. A grapheme count alone cannot predict
how many cells a terminal will use.

## Format a number

To print a padded hexadecimal integer, a grouped count and
a percentage, you can combine functions from `strings` and `fmt`.

```finch
import fmt
import strings

func main() {
    let n = 42
    let total = 1234567
    let hex = strings.formatInt(n, radix: 16)
    print(fmt.padLeft(hex, width: 4, fill: "0"))
    print(fmt.intWithCommas(total))
    print(fmt.percent(7, 8, decimals: 1))
}
```

The same three outputs come from the following fields.

```finch
func main() {
    let n = 42
    let total = 1234567
    let rate = 7.0 / 8.0
    print(f"{n:04x}")       // 002a
    print(f"{total:,d}")    // 1,234,567
    print(f"{rate:.1%}")    // 87.5%
}
```

`fmt.percent` takes a numerator and a denominator. `%` formats a
single ratio. For a value already expressed as `87.5`, write
`f"{value:.1f}%"` to append a literal percent sign.

### Integers

| Field | Output | Meaning |
| --- | --- | --- |
| `{42:+06d}` | `+00042` | Show the sign and pad between it and the digits. |
| `{-42:05d}` | `-0042` | Keep the minus sign in front. |
| `{-42:0>5d}` | `00-42` | Explicit right alignment pads outside the whole value. |
| `{42:08b}` | `00101010` | Binary, at least eight digits wide. |
| `{42:#o}` | `0o52` | Octal with its prefix. |
| `{42:#06x}` | `0x002a` | Hexadecimal with its prefix inside the width. |
| `{-42:#08x}` | `-0x0002a` | Put the zeros after both the sign and prefix. |
| `{42:#06X}` | `0X002A` | Uppercase hexadecimal. |
| `{1234567:_d}` | `1_234_567` | Group decimal digits in threes. |

Use decimal by default. Support all [signed and unsigned integer
types](../../../guide/src/basics.md) at their original widths. Negative
values use a sign and magnitude in every base. The `#` flag adds
`0b`, `0o`, `0x` or `0X` for the corresponding base. Use `,` or `_`
for decimal groups of three. Use `_` for groups of four binary,
octal or hexadecimal digits.

The default sign is `-` for negative values only. Use `+` to show
either sign or a space to reserve one position on positive values.
A leading zero before the width is shorthand for sign-aware zero
padding (`0=`) when there is no explicit alignment. Grouping applies
to these zeros too. For example, `f"{42:08,d}"` yields `0,000,042`.
The extra separator takes the result past the minimum width.

### Floating-point numbers

| Field | Output | Meaning |
| --- | --- | --- |
| `{1234.5:,.2f}` | `1,234.50` | Fixed decimal, two fractional digits. |
| `{12.5:.2e}` | `1.25e+01` | Scientific notation, two fractional digits. |
| `{1234.5:.3g}` | `1.23e+03` | Three significant digits. |
| `{0.875:.1%}` | `87.5%` | Multiply by 100 and append `%`. |
| `{2.5:.0f}` and `{3.5:.0f}` | `2` and `4` | Exact ties round to the even last digit. |
| `{-0.0:.2f}` | `-0.00` | Preserve the sign of zero. |

For `Float64`, use `f`, `e`, `g`, their uppercase forms or `%`.
Default precision is six for those forms. With `g`, precision counts
significant digits. Treat zero precision as one. Use scientific
notation when the rounded decimal exponent is below −4 or at least
the precision. Drop insignificant trailing fractional zeros for `g`.

Without a presentation code or precision, keep the ordinary `Display`
spelling. For an explicit precision on a float, require a presentation
code so the reader can tell whether it counts fractional or significant
digits. Use `.` as the decimal point regardless of machine locale.
Round the stored binary value once for the chosen presentation.
For example, `f"{0.125:.2f}"` yields `0.12`. Render nonfinite values
as `inf`, `-inf` and `nan`, with uppercase equivalents for `F`, `E` and
`G`. Scientific notation uses an explicit exponent sign and at least
two exponent digits.

## Inspect a value

Finch already distinguishes [`Display` and `Debug`](../../../guide/src/stdlib/prelude.md#display).
`Display.description()` gives a reader the useful value.
`Debug.debugDescription()` can include the type name and its fields.

A point can choose its own display text and ask the compiler
to supply its debug description.

```finch
import collections

struct Point: Debug {
    let x: Int
    let y: Int
}

impl Display for Point {
    func description() -> String {
        return f"({self.x}, {self.y})"
    }
}

func main() {
    let p = Point(x: 3, y: 4)
    print(collections.formatDisplay(p))
    print(collections.formatDebug(p))
}
```

The same point can show either representation in a
sentence. A programmer implementing `Debug` by hand can decide
which details to include.

```finch
struct Point: Debug {
    let x: Int
    let y: Int
}

impl Display for Point {
    func description() -> String {
        return f"({self.x}, {self.y})"
    }
}

func main() {
    let p = Point(x: 3, y: 4)
    print(f"Position {p}")
    print(f"Received {p!r}")
    print(f"{p=}")
    print(f"{p=!s}")
}
```

```text
Position (3, 4)
Received Point(x: 3, y: 4)
p=Point(x: 3, y: 4)
p=(3, 4)
```

| Field | What Finch calls | How to format the result |
| --- | --- | --- |
| `{p}` | `Display.description()` | Use the ordinary display text. |
| `{p!r}` | `Debug.debugDescription()` | Format the resulting string. `r` means representation. |
| `{p!s}` | `Display.description()` | Force a conversion to text before applying any format. |

A type with only `Debug` works with `!r`. The compiler must never
silently switch to `Debug` for an ordinary f-string field. A custom
debug implementation can redact a private field. Synthesized `Debug`
includes every stored field, so use it with care in logs.

### Print the expression too

The trailing `=` copies the expression into the output. This is
useful when several nearby values have the same type. It also means
a log line can stay correct when a variable is renamed.

```finch
func main() {
    let n = 42
    let cost = 1234.5
    let path = "data\told"
    print(f"{n=}, {n + 1=}")
    print(f"{cost = :.2f}")
    print(f"{n=:#06x}")
    print(f"{path=}")
}
```

```text
n=42, n + 1=43
cost = 1234.50
n=0x002a
path="data\told"
```

- `{expr=}` uses `Debug` by default. `{expr=!s}` requests `Display`.
- With a format and no conversion, `{n=:#06x}` applies `#06x` to
  the original integer. With a conversion, `{p=!r:>24}` right-aligns
  the debug text. The width applies only to the value.
- Preserve source spelling from the opening brace through the `=`
  and any following whitespace. The formatter must preserve this
  text too. The expression runs once. For example, `f"{it.next()=}"`
  calls [the cursor](cursors.md#pass-a-collection-to-start-over-or-a-cursor-to-resume)
  once, so it consumes at most one item.

**One deliberate change to `Debug`.** Previously
`collections.formatDebug("Finch")` returned the five letters without
quotes. Now `String.debugDescription()` adds double quotes and escapes
quotes, backslashes, tabs, newlines and other control characters
using Finch’s string escapes. This makes an empty string and a string
containing spaces easy to tell apart. Use that rule consistently
in nested values, `!r`, `{expr=}`, `collections.formatDebug` and
[failed expectations](standard-library-gaps.md#understand-a-failing-test).
Plain `Display` continues to print the original string.

### Generic code uses ordinary traits

The compiler can check this helper once from the
`Debug` bound. It works with a built-in value or a custom type.

```finch
func inspect<T: Debug>(_ value: T) -> String {
    return f"{value!r}"
}

func main() {
    precondition(inspect(42) == "42")
    precondition(inspect("ready") == "\"ready\"")
}
```

**Reject** `f"{value}"` inside `inspect`. The bound guarantees only
`Debug`. If the helper needs ordinary display text, require
`T: Display`. The current compiler already checks this distinction
for a call to `formatDisplay`.

```finch,compile_fail
import collections

struct OnlyDebug: Debug {
    let id: Int
}

func main() {
    let demo = OnlyDebug(id: 1)
    print(collections.formatDisplay(demo))
}
```

## Dynamic width and precision

A table can get the column width from its header, and a command-line
flag can choose the precision. Put an `Int` expression in the width
or precision slot.

```finch
func amount(_ value: Float64, width: Int, digits: Int) -> String {
    return f"{value:{width}.{digits}f}"
}

func main() {
    precondition(amount(12.5, width: 10, digits: 2) == "     12.50")
    let width = 8
    let unit = "ms"
    let duration = 42
    print(f"|{duration:>{width - unit.count}}{unit}|")
}
```

The last line prints `|    42ms|`. The unit takes two positions, so
the number gets six. If the unit might exceed the column width,
format the combined string as in the [archiver example](#a-row-from-the-web-archiver).

Evaluate fields from left to right. Within a field, evaluate the
value first, then the width and precision, then perform the conversion
and formatting. Evaluate each expression once. If a Finch `?` returns
an error, discard partial output and skip the later expressions.

Widths and precisions must be nonnegative. Reject invalid constants
at compile time. A negative value computed at runtime fails a checked
precondition at the field. Check size arithmetic before allocation
and never silently wrap a length. Validate user-supplied limits
before formatting. The format itself remains a literal.

## Syntax and diagnostics

### Which strings recognize fields?

Keep the behavior of [ordinary, raw and multiline strings](../../../guide/src/strings-and-collections.md#literals-f-strings-and-raw-strings).
Only an immediately adjacent lowercase `f` before `"` or `"""`
enables brace fields. The letter `f` remains available as a variable
name. An ordinary JSON string keeps its braces.

```finch
func main() {
    let n = 42
    let literal = "{n}"
    precondition(literal != f"{n}")
    precondition(f"{{{n:#06x}}}" == "{0x002a}")
    precondition(f"{n == 42}" == "true")
}
```

Inside an f-string, double a literal brace as `{{` or `}}`.
Keep normal string escapes such as `\n` and `\u{301}`. The braces
inside a Unicode escape belong to that escape. Use the usual
indentation rule for multiline strings. `\(expr)` is an error in every kind of string. A raw f-string can wait.

### Field grammar

```text
field       = "{" expression ["="] ["!r" | "!s"] [":" spec] "}"
spec        = [[fill] align] [sign] ["#"] ["0"] [width] [group]
              ["." precision] [kind]
align       = "<" | ">" | "^" | "="
sign        = "+" | "-" | space
group       = "," | "_"
width       = digits | "{" expression "}"
precision   = digits | "{" expression "}"
kind        = "s" | "d" | "b" | "o" | "x" | "X"
            | "f" | "F" | "e" | "E" | "g" | "G" | "%"
```

`digits` means one or more ASCII decimal digits. `fill` is one
grapheme other than a brace. An `=` after the expression asks for a
label. An `=` **inside the format** means pad after a number’s sign
and prefix. For example, `{n:0=+6d}` prints `+00042` when `n` is 42.

Parse the expression with Finch’s normal grammar. A colon in a call
label or dictionary belongs to the expression. A closure’s braces
belong to the closure. Recognize suffixes only at the top of a field,
after a complete expression. Keep `==` and `!=` intact. A nested
width or precision is just an expression and cannot have a format
of its own. No runtime parser evaluates strings as Finch code.

### What the compiler accepts

| Value before formatting | Allowed options |
| --- | --- |
| `String`, a custom `Display` value or the result of `!r` or `!s` | Text alignment, fill, width, maximum length, optional `s`. |
| An integer | Numeric alignment, sign, width, zero padding, grouping, `d`, `b`, `o`, `x` or `X`. Use `#` only for nondecimal bases. |
| `Float64` | Numeric alignment, sign, width, zero padding, grouping of the integral part, precision and a floating-point code. |
| `Bool` | Ordinary Finch text, `true` or `false`. |

A typed field with no conversion uses the original type. For example,
`{n:04d}` formats a number. `{n!s:0>4}` right-aligns its display
text using a literal zero as fill. Code on a generic `T: Display` can
align its text, but that bound alone cannot justify hexadecimal output.

### Reject cases

Point to the offending character or expression inside the literal.

| Invalid input | Reason and suggested correction |
| --- | --- |
| `f"{name:04d}"` for a `String` | `d` needs an integer. For a four-character column use `{name:>4}`. |
| `f"{n:.2f}"` for an `Int` | Finch requires an explicit conversion. Use `{Float64(n):.2f}`. |
| `f"{n:.2d}"` | Integer precision is undefined. Use `{n:02d}` for two digits on a nonnegative value. |
| `f"{n!r:04x}"` | `!r` has already produced text. Remove `!r` to format the number. |
| `f"{cost:{width}.2f}"` for a `String` width | The width must be an `Int`. Parse and validate it first. |
| `f"{item!r}"` for an item without `Debug` | Request synthesis where supported or implement `Debug` explicitly. |
| `f"{n:08q}"` | Unknown presentation `q`. Suggest valid codes for the type of `n`. |
| `f"{}"` or `f"{n"` | Supply an expression or close its brace. Show how to double a literal brace. |

## Alternatives and tradeoffs

**Why add the `f` prefix?** It lets the reader recognize Python-style
fields immediately. Reinterpreting braces in every string would
change existing JSON, regular expressions and templates. This design
first kept `\(expr)` for existing code, which left two ways to insert a
value. [That form is gone](one-string-interpolation.md).

**Why keep `fmt`?** A table can measure all rows before choosing a
width. A duration formatter can pick a unit. Neither decision belongs
in a single field. Leave those operations in the library.

**How much Python?** Keep familiar alignment, numbers and debug
conversions. Finch counts grapheme clusters, checks types before
execution and uses its own `Display` and `Debug` traits. Defer
locale-sensitive output, user-defined format codes, formatting from
runtime templates and arbitrary nesting.

## Compiler and library work

1. Teach the [lexer](../../../crates/finch-syntax/src/lexer/strings.rs)
   and [parser](../../../crates/finch-syntax/src/parser/expr.rs)
   to separate literal text, expressions and format tokens. Preserve
   source ranges for the label, conversion, flags and each dynamic
   expression. Extend existing tests for nested strings, braces,
   escapes and unterminated fields.
2. Carry each field through the [syntax tree](../../../crates/finch-syntax/src/ast/expr.rs)
   and [typed representation](../../../crates/finch-sema/src/hir.rs).
   Resolve traits and validate flags during [type checking](../../../crates/finch-sema/src/infer.rs).
   Include dynamic width and precision expressions in name resolution,
   capture checking, initialization and isolation.
3. Reuse the [interpolation builder](../../../crates/finch-mir/src/lower_hir/expr.rs).
   Evaluate into temporaries in source order. Emit typed formatting
   operations and append to the same buffer. A literal format is
   parsed once at compile time. Release partial results on every exit.
4. Preserve signedness through [numeric conversion](../../../crates/finch-mir/src/lower_hir/builtins/integers.rs).
   Use an unsigned magnitude for the smallest signed integer. Handle
   finite floats, infinity, NaN and negative zero consistently. Share
   one debug implementation between interpolated values, synthesized
   fields and [ordinary trait calls](../../../stdlib/core/traits.finch).
5. Update the [formatter’s string scanner](../../../crates/finch-fmt/src/scanner.rs)
   and the language server. Keep the literal parts, spaces in a spec
   and the source of `{expr=}` intact. Add highlighting for the
   fields and type-aware suggestions after `:`. Update the guide and
   port the waterfall only after its output matches byte for byte.

### Regression cases from the current compiler

The [unsigned conversion check](../../kani-regressions.md#language-and-library-regressions)
exercises the full decimal spelling of the largest unsigned integer.

These are observations from native debug and release builds at
`1a4f209`. The compiler regression tests now exercise the shared
conversion paths in both profiles.

| Input | At `1a4f209` | Required result |
| --- | --- | --- |
| Interpolate a `UInt64` with all bits set | `-1` | `18446744073709551615` |
| Interpolate `let half = 0.5` | `Float64` | `0.5` |
| `collections.formatDebug([1, 2])` | Empty string | `[1, 2]` |
| `collections.formatDebug("Finch")` | `Finch` | `"Finch"` |

### How to check this RFC

```sh
finch doctest docs/rfcs/closed/f-strings.md --run
finch doctest docs/rfcs/closed/f-strings.md --run --release
```

All examples are runnable. The [diagnostic tests](../../../crates/finch-sema/tests/f_strings.rs)
cover the rejection table. Check the examples on every target, including
the exact spaces in the waterfall row, limits of each integer type,
halfway rounding, escaped braces, one evaluation per expression and
a second `finch fmt` pass that leaves every printed byte unchanged.
