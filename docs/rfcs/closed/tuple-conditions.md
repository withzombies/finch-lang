# RFC — Name the parts of an optional tuple in a condition

**Status** — Implemented on 24 December 2026. The rules are in the guide under
[Naming the parts of a tuple](../../../guide/src/enums-and-matching.md#naming-the-parts-of-a-tuple).
The proposal had a second half, wrapping values without `.some`. It was
[turned down](#turned-down-values-without-some), and a fix that writes the `.some` was built
in its place. *Before* describes the compiler at `70462fb6` (December 2026).

## Summary

`let` took a tuple apart in a statement and in a `for` loop, but not in a condition. Now it
does in `if let`, `guard let` and `while let`:

```finch
import strings

func readSetting(_ line: String) -> String {
    guard let (key, value) = strings.splitOnce(line, separator: "=") else { return "empty" }
    return f"{key} is {value}"
}

func main() { print(readSetting("color=green")) }     // color is green
```

`let` still takes only names. A pattern that tests a value needs `case let`. No program that
compiled before changes its meaning, and nothing is new at run time.

## Motivation

Before, `guard let (a, b) = pair()` gave this error:

```text
error[E0100]: `let` in a condition binds one name
  = help: write `case let .some((a, b)) = value`
```

People avoided the long form that the message named. The URI parser in the standard library
bound one name and read positions:

```finch,ignore
if let fragPair = strings.splitOnce(rest, separator: "#") {
    rest = fragPair.0
    fragment = .some(fragPair.1)
}
```

The guide [asks for names instead of positions](../../../guide/src/basics.md#tuples), and the
lint `L0016` repeats it. In a condition the language made the better form the longer one.

We counted in the standard library at `70462fb6` (384 files) and in a copy of `finch-wisps`
at `172e7d7` (349 files):

| Taking apart an optional tuple in a condition | Standard library | Wisps |
| --- | ---: | ---: |
| `case let .some((a, b)) = ...` | 6 | 5 |
| One name, then `.0` or `.1` in the next lines | 27 | 8 |
| One name, then `let (a, b) = name` in the next lines | 0 | 16 |
| **Places that the short form serves** | **33** | **29** |

So 51 of 62 places avoided the form that the message recommended. We found no reason against
tuples in the guide, the design book or the history. The syntax tree had room for one name
since the first parser (`5c77f91b`).

## The rules

After `let` in a condition stands a name, or a tuple of names, `_` and further tuples, with an
optional type annotation as in a statement. The value must be an optional. `let` opens that
one layer and applies the pattern to the content. Several conditions work as before, and
later ones see the names.

Optionals inside the tuple stay optionals:

```finch
func rings() -> (Int?, Int?)? { .some((.some(1), nil)) }

func main() {
    if let (left, right) = rings() { print(f"{left ?? 0} {right ?? 0}") }     // 1 0
}
```

| Written | Result |
| --- | --- |
| `while let (i, bird) = cursor.next()` | Works |
| `if let (_, (a, b)) = nested` | Works |
| `if let (a, b): (Int, String) = pair` | Works |
| `if let (a, b)`, without `=` | Refused. The short form needs a variable of that name. |
| `if let (1, b) = pair` | Refused. A value in the pattern is a test. Write `if case let .some((1, b)) = pair`. |
| `if let _ = x` | Refused. Write `x != nil`. |
| `if let .ok(a) = result` | Refused. Cases need `case let`. Before, this gave four errors. Now it gives one. |
| `if let Point(x: a) = point` | Refused. Finch has no struct patterns. |
| `if let (a, b) = (x, y)` | Refused, `E0335`. The help is "write one condition for each optional, as in `let a = x, let b = y`". |

The last row could have opened both optionals. Then the same line would mean two things,
depending on the type on the right. Swift refuses it as well.

### In the compiler

The condition holds a pattern in place of a name. The parser uses the pattern code of `let`
statements and `case let`. The type checker turns a tuple into the case `.some((a, b))`, so
ownership, closures and code generation did not change. A part named `_` ends with the
condition, unless something else holds it.

`L0016` also looks at conditions now, because its advice can be followed there. It has no
automatic fix for them.

## Turned down: values without `.some`

The other half proposed that the compiler reads `return n` as `return .some(n)` where the
type is known to be `T?`, one layer deep. It also proposed that `x == 3` compares an `Int?`,
and that a lint removes each `.some` that is no longer needed. Ryan decided on 24 December 2026:

| Question | Answer |
| --- | --- |
| 67. Tuples of names in `if let`, `guard let` and `while let` | **Yes**, if Swift allows it. It does. |
| 68. A value becomes `.some(value)` where `T?` is known | **No.** It stays explicit. |
| 69. `x == 3` works for `x: Int?` | **Definitely not.** To decide something about an optional, unwrap it first with a `guard` or a `match`. |
| 70. A default lint removes a `.some` that is not needed | **No.** A fix that *adds* it is accepted. |

The cost of the explicit form is real but small. In code the library has 1655 `.some(` and
Wisps 1151:

| `.some(` in code | Standard library | of it in tests | Wisps | of it in tests |
| --- | ---: | ---: | ---: | ---: |
| Constructions | 971 | 295 | 737 | 447 |
| Beside `==` or `!=` | 568 | 539 | 391 | 326 |
| Patterns | 116 | 40 | 23 | 8 |

Outside tests that is one construction in 80 lines of the library. A third of all are
comparisons, and nearly all of those are assertions such as
`#expect(u.port == .some(8443))`. That form stays legal and gives no warning.

What speaks for the explicit form:

- **Layers stay visible.** In Swift 6.4.2 a function that returns `Int??` may `return find(name)`
  with an `Int?`. It compiles silently, and a caller that asks `== nil` gets `false` for a name that was not
  found. Finch reports `E0371`.
- **Swift paid for the convenience at its edges.** [SE-0121](https://github.com/swiftlang/swift-evolution/blob/main/proposals/0121-remove-optional-comparison-operators.md)
  removed `<` for optionals, because a person without a pet passed the filter `pet?.age < 6`.
  [SE-0123](https://github.com/swiftlang/swift-evolution/blob/main/proposals/0123-disallow-value-to-optional-coercion-in-operator-arguments.md)
  wanted to stop wrapping for operators and was
  [rejected](https://forums.swift.org/t/rejected-se-0123-disallow-coercion-to-optionals-in-operator-arguments/3479),
  so `z ?? 7` compiles for a plain `z`, with a warning. `d["x"] = nil` removes the key
  of a `[String: Int?]`. An enum with its own case `none` needs a warning too.
- **One spelling.** With wrapping, `.some` would still be needed for cases such as
  `.some(.left)`, for nested optionals and where no type is known.
- **A change of a type is noticed.** If a parameter changes from `T` to `T?`, every caller
  shows up.

### What was built instead

`finch lint --fix` and the editor write the missing `.some(...)`, as described under
[Adding a missing `.some`](../../../guide/src/testing-formatting-and-editors.md#adding-a-missing-some).
The error stays an error, and the source shows the result. The edit exists only where one
reading fits: a `T` where exactly `T?` is expected, and a leading-dot case that only the
content has. An `Int?` for an `Int??` gets an explanation and no edit.

A comparison gets no edit either. Its help shows how to unwrap, with the names of the program:

```finch,compile_fail
struct User { let age: Int? }

func isThree(_ user: User) -> Bool { user.age == 3 }
```

```text
error[E0371]: type mismatch in comparison operand: expected `Int?`, found `Int`
  = help: `user.age` may be `nil`. Unwrap it first: `guard let age = user.age else { ... }`, `if let age = user.age, age == 3 { ... }` or a `match`
```

## Prior art

| Language | A tuple in a condition | A plain value for an optional |
| --- | --- | --- |
| **Swift** | `if let (a, b) = pair()` works, also with `_`, nested tuples, `guard` and `while` | Wrapped everywhere, also in operators and into nested optionals |
| **Rust** | `if let Some((a, b)) = pair()` and [`let ... else`](https://rust-lang.github.io/rfcs/3137-let-else.html), with any pattern | Written as `Some(value)` |
| **Zig** | `if (pair()) \|p\|`, then `p[0]` | [Wrapped](https://ziglang.org/documentation/master/#Type-Coercion-Optionals) |
| **Kotlin** | No layers. A `null` check, then `val (a, b) = pair` | Nothing to wrap, but [`Map.get`](https://kotlinlang.org/api/core/kotlin-stdlib/kotlin.collections/-map/get.html) cannot tell a stored `null` from a missing key |

Finch takes the short condition from Swift and the explicit value from Rust.

## How we counted

A script split the files into tokens, so comments and text do not count. Whatever follows
`case` up to `=>`, `=` or `if` is a pattern. Tests are `*_tests.finch`, folders named `tests`
and functions with `@Test`. The rows for `.0` and for a second `let` are a text search over
the 12 lines after a condition, and a few hits may be something else. We ran the Swift
statements with Swift 6.4.2. The Rust, Zig and Kotlin rows come from their documentation.
