# RFC — Return a value where an optional is expected

**Status** — Accepted in part on 24 December 2026: tuples in conditions (question 67). Turned down: wrapping
values (68), `x == 3` for an optional (69) and a lint that removes `.some` (70). Not implemented yet. *Today* describes the compiler at `70462fb6`
(December 2026). Examples marked `ignore` show the proposed syntax and do not compile.
Those marked `compile_fail` are refused today.

## Summary

Two small things stop people who come from Swift, Kotlin or C#. A function that returns
`Int?` cannot `return n`. And `guard let (a, b) = pair()` is refused, although
`let (a, b) = pair` is fine.

We recommend allowing both, each with a narrow rule:

```finch,ignore
func port(of scheme: String) -> Int? {
    match scheme {
        case "http" => 80
        case _ => nil
    }
}

guard let (name, rest) = splitOnce(line) else { return nil }
```

1. **One layer, at a known type.** Where the program already says `T?`, the compiler reads
   `value` as `.some(value)`. A value that is itself an optional is never wrapped.
2. **Names in a tuple.** After `if let`, `guard let` and `while let` may stand what may
   stand after `let`: names, `_` and tuples of them.

The first rule also covers comparisons: `x == .some(3)` keeps working, and `x == 3` means the
same when `x` is an `Int?`.

No program that compiles today changes its meaning. Nothing changes at run time. The price
is that `.some(value)` stays necessary in a few places, so there are two forms, and a lint
has to keep them apart. [Doing nothing](#do-nothing) is a reasonable answer to the first
part. The second part does not depend on it.

## Motivation

### Returning a value

This program is refused:

```finch,compile_fail
func first(_ n: Int) -> Int? {
    if n > 0 { return n }
    return nil
}

func main() { print(f"{first(3) ?? 0}") }
```

```text
error[E0371]: type mismatch in return value: expected `Int?`, found `Int`
  = help: Finch does not wrap values for you. Write `.some(value)`
```

The message is good and the repair is seven characters. The question is what those
characters tell a reader. The signature says `Int?`, `n` is an `Int`, and there is only
one thing `return n` could mean.

### Taking a tuple apart

`let` takes a tuple apart in a statement and in a `for` loop, but not in a condition:

```finch,compile_fail
func pair() -> (Int, Int)? { .some((1, 2)) }

func main() {
    guard let (a, b) = pair() else { return }
    print(f"{a} {b}")
}
```

```text
error[E0100]: `let` in a condition binds one name
  = help: write `case let .some((a, b)) = value`
```

Here the cost is larger than the message suggests, because people avoid the long form. The
URI parser in the standard library binds one name and reads positions:

```finch,ignore
if let fragPair = strings.splitOnce(rest, separator: "#") {
    rest = fragPair.0
    fragment = .some(fragPair.1)
}
```

The guide [asks for names instead of positions](../../../guide/src/basics.md#tuples), and a
lint, `L0016`, repeats it. In a condition the language makes the better form the longer one.

### How often

We counted in the standard library at `70462fb6` (384 files) and in a copy of
`finch-wisps` at `172e7d7` (349 files). [How we counted](#how-we-counted) has the limits.

| `.some(` in code | Standard library | of it in tests | Wisps | of it in tests |
| --- | ---: | ---: | ---: | ---: |
| After `return` | 215 | 19 | 79 | 7 |
| Body of a `match` arm | 220 | 5 | 25 | 5 |
| Last expression of a block | 73 | 42 | 66 | 18 |
| Labeled argument or field | 178 | 101 | 188 | 134 |
| Argument without a label | 52 | 32 | 177 | 134 |
| Assignment, or `let` with a type | 120 | 30 | 32 | 5 |
| Inside `.ok(...)` or `.err(...)` | 76 | 39 | 62 | 39 |
| Element of an array, dictionary or tuple | 33 | 23 | 106 | 103 |
| Inside another `.some(`, or `Optional.some(` | 4 | 4 | 2 | 2 |
| **All constructions** | **971** | **295** | **737** | **447** |
| Beside `==` or `!=` | 568 | 539 | 391 | 326 |
| Patterns | 116 | 40 | 23 | 8 |
| **Total** | **1655** | **874** | **1151** | **781** |

Three things stand out:

- **The rule would reach up to 911 of 971 constructions** in the library and 673 of 737 in
  Wisps. Nearly all others hold a case such as `.some(.left)`, which
  [stays as it is](#what-is-not-wrapped).
- **Comparisons are the largest group of all**, a third of every `.some(` in both. Most are in
  tests, such as `u.port == .some(8443)`. Outside tests there are 29 in the library and 65 in
  Wisps, for example `claims.iss != .some(issuer)`. There, only arguments (97) and
  `return` (72) are more frequent. A rule that leaves comparisons out would miss the case that
  people meet most, so [they have a rule of their own](#comparisons).
- **Outside tests it is not everywhere.** The library has 676 constructions in 53,917 lines,
  one in 80, and 161 of them are in the two files with the tables for HTTP header
  compression. This is a small daily cost, not a large one.

For tuples:

| Taking apart an optional tuple in a condition | Standard library | Wisps |
| --- | ---: | ---: |
| `case let .some((a, b)) = ...` | 6 | 5 |
| One name, then `.0` or `.1` in the next lines | 27 | 8 |
| One name, then `let (a, b) = name` in the next lines | 0 | 16 |
| **Places that the short form would serve** | **33** | **29** |

So 51 of 62 places avoid the form that the message recommends. Wisps reads a token this way:

```finch,ignore
guard let parts = strings.splitOnce(value, separator: " ") else { return nil }
let (scheme, token) = parts
```

That is the evidence for the second part.

### Why the rules exist

We looked for the reasons in the guide, the design book, the closed RFCs and the history.

- **Results** are never wrapped, by decision. The [book](../../../book/errors.md) says: "There
  is no implicit wrapping, default error type, or alternative result notation." Its
  [plan](../../../book/plan.md) asks for a test that refuses "implicit wrapping of a success
  return".
- **Optionals** got no such decision that we could find. They follow from the general rule
  that types must be equal. The sentence "Finch does not wrap values for you" arrived with
  the help texts in `8a014464`, on 21 December 2026, and the guide does not state it.
- **Tuples in conditions** have been left out since the first parser (`5c77f91b`). The syntax
  tree has room for one name there. The same commit `8a014464` replaced a confusing error
  with today's message. We found no reason against tuples.

The best reason for the explicit form is the one the project uses elsewhere: one spelling
per operation, and no guesses. The rule below has to pass that test.

## Guide-level explanation

*This section is written as the guide would be.*

### A value where an optional is expected

`T?` holds a `T` or `nil`. Where Finch expects a `T?`, write the value or write `nil`:

```finch,ignore
struct Bird {
    let name: String
    let ring: Int? = nil
}

func ring(of name: String) -> Int? {
    if name == "Pip" { return 41 }
    return nil
}

func main() {
    let bird = Bird(name: "Pip", ring: 41)
    var latest: Int? = nil
    latest = 42
    assert(ring(of: "Pip") == 41)
    print(f"{bird.ring ?? 0} {latest ?? 0}")     // prints 41 42
}
```

`return 41` means `return .some(41)`. The compiler adds `.some` in one situation: the type
is known to be `T?`, and the value is a `T`.

Without a type there is nothing to go by. `var latest = 42` is an `Int`, and assigning
`nil` to it is an error, as it always was.

### An optional is never wrapped again

`Int??` has three states, for example "never looked", "looked and found nothing" and
"found 7". Say which one you mean:

```finch,compile_fail
func find(_ name: String) -> Int? { nil }

func cached(_ name: String) -> Int?? { return find(name) }

func main() { print(f"{cached("Bob") == nil}") }
```

```text
error[E0371]: type mismatch in return value: expected `Int??`, found `Int?`
```

Did the author want "looked and found nothing", or to pass on that there is no entry? The
compiler does not choose. Write `.some(find(name))` for the first. The same function
compiles in Swift, and `cached("Bob") == nil` is `false` there.

### Taking a tuple out of an optional

```finch,ignore
if let (key, value) = strings.splitOnce(line, separator: "=") {
    print(f"{key} is {value}")
}
```

`if let` opens **one** optional, the one on the right. The names get the parts as they are.
If the tuple holds optionals, they stay optionals:

```finch
func rings() -> (Int?, Int?)? { .some((.some(1), nil)) }

func main() {
    if case let .some((left, right)) = rings() {     // proposed: if let (left, right) = rings()
        print(f"{left ?? 0} {right ?? 0}")           // prints 1 0
    }
}
```

To need two values, write two conditions. This works today:

```finch
func sum(_ x: Int?, _ y: Int?) -> Int? {
    if let a = x, let b = y { .some(a + b) } else { nil }
}
```

A tuple of two optionals is not an optional, so `if let (a, b) = (x, y)` is refused. It
cannot look as if it opened both.

## Reference-level explanation

### The rule for values

An expression in a place of type `T?` is read as `.some(expression)` if

1. the type of the place is **known** before the compiler looks at the expression,
2. the type of the expression is **not** an optional, and
3. `.some(expression)` would be accepted there.

This happens once. For a place of type `Int??` an `Int` would need two layers and is refused.

By the third condition, the rule has no meaning of its own. Everything else follows from
what the explicit form does today: `let x: UInt8? = 5` makes a `UInt8`, a closure fits a
`(() -> Void)?`, and a value fits an `(any Display)?` after it is boxed.

### When a type is known

| Place | Known from |
| --- | --- |
| `return value`, last expression of a function or method | The signature |
| `let x: T? = value`, assignment, `table[key] = value` | The annotation, the variable, the value type of the dictionary |
| Argument, default argument, field, field default | The declaration, with type arguments from the receiver, the expected result or `<...>` |
| Payload of a case, as in `.ok(value)` | The expected `Result<T?, E>` |
| Element of `[T?]`, `[K: T?]` or a tuple | The expected collection or tuple type |
| Branches of `if` and `match` | The type expected of the whole expression |
| Result of a closure | Its annotation, or the function type of the parameter |

The type is **not** known if it comes only from a neighbor: an earlier element, another
branch, an earlier `return` in a closure, or another argument that settles `T`. The order of
the lines would then decide what compiles. These stay refused, with today's error:

```finch,compile_fail
func show(_ x: Int?) {
    let both = [x, 3]                       // expected `Int?`, found `Int`
    let one = if both.isEmpty { x } else { 3 }   // the same
}
```

Write the type, `let both: [Int?] = [x, 3]`, and it compiles.

### Each case

| Case | Result | Why |
| --- | --- | --- |
| `nil` for `T??` | The outer `.none`, as today | No change. `.some(nil)` is the inner one. |
| `cache["Bob"] = 3` for `[String: Int?]` | Stores `.some(3)` | An assignment expects the value type, `Int?` |
| `cache["Bob"] = nil` | Stores `nil` and keeps the key, as today | The guide [describes it](../../../guide/src/strings-and-collections.md) |
| Body of `func f<T>(_ a: T) -> T? { a }` | Wraps | In the body, `T` is not an optional. If a caller uses `T = Int?`, a layer is added, as `.some(a)` does. |
| Calling `func pick<T>(_ a: T?, _ b: T)` with `pick(1, 2)` | Refused | `T` is not known before the arguments |
| `same(n)` for `let b: Int? = same(n)`, with `func same<T>(_ v: T) -> T` | `T` is `Int?`, as today, and `n` is wrapped | The expected result settles `T` first, which does not change |
| Trait method `next() -> Int?` implemented as `next() -> Int` | Refused, `E0273` | Signatures must match. Only values are wrapped. |
| `func next() -> Self.Item?` | Wraps an `Item` | If `Item` is an optional itself, the author writes `.some` |
| `Result<Int?, E>` and `.ok(n)` | Wraps inside `.ok` | `.ok` itself is still written |
| `Result<Int, E>` and `n` | Refused, as today | [See below](#also-wrap-results) |
| `a ?? 5` where `Int?` is expected | The result is wrapped | `a ?? 5` is an `Int` |
| `n ?? 5` with `n: Int` | Refused, `E0335` | The left side is never wrapped |
| `f"{x}"` with `x: Int?` | Refused, `E0398` | [Decided earlier](../closed/one-string-interpolation.md#optionals). That is opening, not wrapping. |
| `match x { case 3 => ... }` with `x: Int?` | Refused, `E0343` | Patterns say what they open |
| Decoding | No change | A decoder makes the optional at run time. `let note: String? = "hold"` works as a default. |

### What is not wrapped

**Cases with a leading dot.** `.left` is looked up in the type that is expected, and that
is the optional:

```finch,compile_fail
enum Side { case left
    case none }

func main() { let side: Side? = .left }
```

```text
error[E0352]: type `Side?` has no member `.left`
```

Looking in both types would be a guess. `.none` exists in both and means `nil` today. Swift
allows this and has to warn about it. Write `Side.left` or `.some(.left)`. The error gets
this help: "write `.some(.left)`".

**Whole collections.** `[Int]` does not become `[Int?]`. It would be a new array with every
element copied, and nothing in the source would show that cost:

```finch,compile_fail
func total(_ rings: [Int?]) -> Int { rings.count }

func main() {
    let found = [1, 2]
    print(total(found))     // expected `[Int?]`, found `[Int]`
}
```

`found.map { n in .some(n) }` shows the work. In a literal, `[1, nil]` for `[Int?]`, each
element is wrapped as it is made.

**Functions.** An `(Int) -> Int` is not an `(Int) -> Int?`. The compiler would have to make
a second function around it:

```finch,compile_fail
func twice(_ n: Int) -> Int { n * 2 }
func use(_ f: (Int) -> Int?) -> Int? { f(1) }

func main() { print(f"{use(twice) ?? 0}") }
```

```text
error[E0371]: type mismatch in argument: expected `(Int) -> Int?`, found `(Int) -> Int`
```

A closure written on the spot is fine, because its result is a place with a known type:
`use { n in twice(n) }`.

### Comparisons

`x == 3` is no place with a type, so it needs a sentence of its own:

> If the left side of `==` or `!=` is a `T?` and the right side is a `T`, the right side is
> read as `.some(...)`.

`x == 3` is then true if `x` is present and 3, and `x != 3` is true for `nil`. The left side
decides, as it does today: `3 == x` is refused already for `x: UInt8`. So `3 == x` stays an
error for an optional too, and its help becomes "put the optional on the left".

| Written, with `x: Int?` | Today | Proposed |
| --- | --- | --- |
| `x == .some(3)` | Works | The same meaning. The lint suggests `x == 3`. |
| `x == 3`, `x != 3` | Refused, `E0371` | Means `x == .some(3)`, `x != .some(3)` |
| `x == nil`, `x == y` with `y: Int?` | Works | No change |
| `x == .some(.left)`, for an enum | Works | No change, and the lint is silent |
| `3 == x` | Refused, `E0371` | Refused, with the new help |

A check such as `if claims.iss != issuer { return .err(.wrongIssuer) }` stays safe. A missing
issuer is `nil`, which is not equal to any `String`, so it is refused as before.

The conditions above still hold. `table["a"] == 1` is refused if the table holds `Int?`,
since that needs two layers. `n == nil` is refused for an `n` that is no optional.

`<`, `<=`, `>` and `>=` do not change. Finch gives optionals no order, and that is what
keeps `age < 6` from being true for somebody without an age. Swift
[removed](#prior-art) that order after it caused such mistakes.

### Tuples in conditions

After `let` in a condition may stand a name, or a tuple of names, `_` and further tuples,
with an optional type annotation as in a statement. The value must be an optional. One layer
is opened and the pattern is applied to the content. Several conditions, separated by commas,
work as before, and later ones see the names.

| Written | Result |
| --- | --- |
| `while let (i, bird) = cursor.next()` | Works |
| `if let (_, (a, b)) = nested` | Works |
| `if let (a, b)`, without `=` | Refused. The short form needs a variable of that name. |
| `if let (1, b) = pair` | Refused. A value in the pattern is a test. Write `if case let .some((1, b)) = pair`. |
| `if let _ = x` | Refused. Write `x != nil`. |
| `if let .ok(a) = result` | Refused. Cases need `case let`. Today this gives four errors. It should give one that says so. |
| `if let Point(x: a, y: b) = point` | Refused. Finch has no struct patterns anywhere, and this RFC adds none. |
| `if let (a, b) = (x, y)` | Refused, `E0335`. Today's text for `if let a = (x, y)` is "optional unwrapping requires an optional `T?`, found `(Int?, Int?)`". The help becomes "write `if let a = x, let b = y`". |

So `let` always takes names, and `case let` is for a pattern that can fail in itself.

### One spelling

The compiler accepts `.some(n)` everywhere. It must, for nested optionals, for cases, where
no type is known, and in patterns. To keep one spelling, a new lint `redundant-some` reports
a `.some(value)` that the rule would add, and `finch lint --fix` removes it. It is on by
default, like `prefer-is-empty`. It also turns `if case let .some((a, b)) = pair` into
`if let (a, b) = pair` when the pattern has only names. `finch fmt` cannot do this, because
it does not know types.

The rule for people is short: **write the value; write `.some` when it is a case, an
optional already, or when no type is written.**

### In the compiler

`finch-sema` already has a conversion with the same shape. A value in a place of type
`any Display` is boxed by `convert` in [infer.rs](../../../crates/finch-sema/src/infer.rs), and
the caller writes nothing. The new step stands beside it and produces the node that
`.some(value)` produces today. MIR, code generation and the runtime see no difference.

| Part | Work |
| --- | --- |
| Wrapping | A third step in `convert`. `return` and `let` do not call `convert` yet, only the part for functions. |
| Literals | A number gets the expected type `UInt8?` today and falls back to `Int`. Pass `UInt8` on. The same for arrays, dictionaries and closures. |
| Known or from a neighbor | Array elements, `else`, later `match` arms, closure returns and generic arguments all use one kind of hint today. Mark where it comes from. **This is the hard part.** |
| Defaults | `eval_const_expr` accepts `.some(constant)`. Accept the constant alone. |
| Comparison | One case in `check_comparison` |
| Conditions | `IfCondition::Let` holds a pattern in place of a name. Several passes, the lints and the editor read it. The parser already builds a `case let` when it recovers from the error, so lowering exists. |

**Existing programs.** The step runs only where `E0371` is reported today, and Finch has no
overloading by type that could pick another function. So no program changes its meaning. An
expression is first checked against `T?` itself. Only literals look at `T`. That keeps
`let x: Int? = decode(text)` with a generic result as it is.

**Error messages.** A wrong type gives the same message. `let x: UInt8? = 300` gets a better
one, that 300 does not fit. There is no search over several conversions, so no error moves
to a distant place. One thing gets worse: the help "write `.some(value)`" now appears
rarely, so it must explain itself, for example "`find(name)` is already an optional".

**Run time.** The same enum value as today. Counts, `Drop`, `Send` and tasks behave as for
the explicit form. Nothing depends on the number of workers.

## Drawbacks

- **Two forms remain.** `return n` and `return .some(.left)` stand side by side. A lint is
  weaker than a language with one form.
- **The type is less visible at the place of use.** `Bird(name: "Pip", ring: 41)` does not
  show that `ring` may be missing. The declaration and the editor do.
- **Results and optionals differ.** `return n` works for `Int?` and not for
  `Result<Int, E>`.
- **A changed type is noticed less often.** If a parameter changes from `T` to `T?`, callers
  keep compiling. For a library that is an advantage. In an application it hides that nobody
  passes `nil`. Going from `T?` to `T` still shows an error wherever `nil` or an optional arrives.
- **A lot of text changes**, about 1,400 places in the library and up to 200 in the guide, by an
  automatic fix that has to be right.

### Which mistakes does the explicit form prevent today?

We found one kind, the nested optional in `cached` above, and the rule keeps that error. We
found no other mistake that `.some` prevents. Forgetting that a value may be `nil` is
the opposite direction, and it stays an error everywhere.

## Rationale and alternatives

### Is it a guess?

A guess would be a rule that sometimes picks the wrong meaning. Here the type is written, the
value has another type, and exactly one reading fits. In every place where two readings
exist, the nested optional, `.none` and a type from a neighbor, the rule stops. That is why
we recommend it although Finch prefers explicit rules.

### Do nothing

Keep `.some`. The message is exact, and one form serves everywhere. This has no cost and no
risk. If one spelling matters more than the first hour of a new user, it is the right
choice for values. A machine-applicable fix on `E0371` would then help: today the message has
only a text. We still recommend part two in this case.

### Wrap everywhere, as Swift does

Also nested optionals, neighbors, `[Int]` to `[Int?]` and functions. This needs no list of
exceptions. But `cached` then compiles with a meaning that the author may not have chosen,
and arrays are copied out of sight.

### Only for `return`

It is the smallest change, and it would reach 215 of 971 constructions. `ring: 41` and
`latest = 42` would still fail, and the reader would ask why.

### Also wrap results

`return n` for `Result<Int, E>`. The book refuses it, and we agree. `.ok` stands beside
`.err` in the same function and marks the successful end. An optional has no second case
with content, and `nil` is already short. Rust's experience is
[mixed](#prior-art). This RFC does not reopen the question.

### A shorter word instead

A postfix mark or a function `some(n)` saves four characters and adds another form.

### A library instead of a language change

A library cannot do either part. A generic parameter such as Rust's `Into<Option<T>>` works
for arguments only, moves the noise into signatures, and wraps differently depending on `T`.

### Tuples with a different reading

`if let (a, b) = (x, y)` could open both. Then the same line would mean two things,
depending on the type on the right. Two conditions already say it clearly.

## Prior art

| Language | What it does | What it teaches |
| --- | --- | --- |
| **Swift** | Wraps [in calls, assignments and operators](https://github.com/swiftlang/swift-evolution/blob/main/proposals/0123-disallow-value-to-optional-coercion-in-operator-arguments.md). `if let (a, b) = pair()` works. | The convenience was never in doubt. The trouble came from operators, nesting and `.none`. |
| **Swift, order** | [SE-0121](https://github.com/swiftlang/swift-evolution/blob/main/proposals/0121-remove-optional-comparison-operators.md) removed `<` for optionals. A person without a pet passed the filter `pet?.age < 6`. `==` stayed, as "still useful", with results that are "unsurprising". | Allow `==`, never `<` |
| **Swift, operators** | [SE-0123](https://github.com/swiftlang/swift-evolution/blob/main/proposals/0123-disallow-value-to-optional-coercion-in-operator-arguments.md) wanted to stop wrapping for operators, because `z ?? 7` compiles for a plain `z`. It was [rejected](https://forums.swift.org/t/rejected-se-0123-disallow-coercion-to-optionals-in-operator-arguments/3479), and the compiler warns now. | Decide it at the start. The left side of `??` is never wrapped. |
| **Swift, nesting** | In a `[String: Int?]`, `d["x"] = nil` [removes the key](https://forums.swift.org/t/dictionary-with-optional-values/2675). [SE-0230](https://github.com/swiftlang/swift-evolution/blob/main/proposals/0230-flatten-optional-try.md) later flattened the `T??` from `try?`. | A hidden layer confuses people. Finch keeps every layer written. |
| **Swift, `.none`** | An enum with a case `none` [met `Optional.none`](https://forums.swift.org/t/optional-enum-with-case-none/19126). The compiler warns. | Do not look for a case in two types |
| **Kotlin** | `T` is a subtype of `T?`, and [a `T?` holds a value or `null`](https://kotlinlang.org/docs/null-safety.html). There are no layers. | Nothing to wrap, but [`Map.get`](https://kotlinlang.org/api/core/kotlin-stdlib/kotlin.collections/-map/get.html) cannot tell a stored `null` from a missing key. Finch can. |
| **C#** | A value type [converts implicitly](https://learn.microsoft.com/en-us/dotnet/csharp/language-reference/builtin-types/nullable-value-types) to `T?`. Operators are lifted, and `<` with `null` is `false`. | The conversion is accepted. Lifting every operator is more than we want. |
| **Zig** | The payload and `null` [coerce to `?T`](https://ziglang.org/documentation/master/#Type-Coercion-Optionals), also inside an error union | A language that avoids hidden work accepts this conversion, since it costs nothing |
| **Rust** | No coercion. [`From<T> for Option<T>`](https://doc.rust-lang.org/std/option/enum.Option.html#impl-From%3CT%3E-for-Option%3CT%3E) exists. When it was [discussed](https://internals.rust-lang.org/t/ergonomic-optional-parameters-impl-t-from-t-for-option-t/3112), the objection was that `None` and `Some(42)` change meaning with the inferred type. | The strongest argument against. It is about `Option<Option<T>>` and inferred types, the two places where our rule stops. |
| **Rust, `Ok`** | A designer [argued for `Ok`-wrapping](https://without.boats/blog/why-ok-wrapping/) and described "vocal, immediate, and even emotional opposition". For `try` blocks the last opponent in the language team [changed his mind](https://github.com/rust-lang/rust/issues/70941). | The dispute lasted years and is about hiding a failure. An optional parameter hides none. |
| **Rust, let-else** | [Any pattern that can fail](https://rust-lang.github.io/rfcs/3137-let-else.html), so `let Some((a, b)) = pair() else { ... }` | One form with full patterns. Finch has it as `case let`, and `let` is the short form. |
| **OCaml** | Values need `Some`. An optional argument is passed as [`~step:3`](https://ocaml.org/manual/5.3/lablexamples.html), without it. | Even a strict language drops the word where the declaration says it |
| **TypeScript** | [`T \| undefined`](https://www.typescriptlang.org/docs/handbook/2/everyday-types.html#null-and-undefined) is a union. A `T` fits without a step. | As in Kotlin: short, and layers are lost |

The same task in three languages:

```swift
func port(_ s: String) -> Int? { s == "http" ? 80 : nil }
if let (key, value) = split(line) { print(key, value) }
```

```rust
fn port(s: &str) -> Option<u16> { if s == "http" { Some(80) } else { None } }
if let Some((key, value)) = split(line) { println!("{key} {value}") }
```

```zig
fn port(s: []const u8) ?u16 { return if (std.mem.eql(u8, s, "http")) 80 else null; }
if (split(line)) |pair| { std.debug.print("{s} {s}\n", .{ pair[0], pair[1] }); }
```

Languages that write `T?` convert. Languages that write `Option` do not. Finch writes `T?`
and `nil`, and its readers bring that expectation.

## Before and after

From [uri/parser.finch](../../../stdlib/uri/parser.finch):

```finch,ignore
// today
case "http" => .some(80)

if let queryPair = strings.splitOnce(rest, separator: "?") {
    rest = queryPair.0
    query = .some(queryPair.1)
}

// proposed
case "http" => 80

if let (before, after) = strings.splitOnce(rest, separator: "?") {
    rest = before
    query = after
}
```

From [bignum/signed.finch](../../../stdlib/bignum/signed.finch):

```finch,ignore
// today
guard case let .some((sign, body)) = splitSign(s) else { return .err(.invalidSyntax(s)) }

// proposed
guard let (sign, body) = splitSign(s) else { return .err(.invalidSyntax(s)) }
```

From the tests of the URI module:

```finch,ignore
#expect(u.port == .some(8443))      // today
#expect(u.port == 8443)             // proposed
```

## Verification

- An accepted and a refused test for every row of the three tables in the reference, each
  with its message and place.
- **The same program twice.** Apply `lint --fix` to the standard library and compare the MIR
  before and after. It must be identical, except for source positions. The tuple
  conditions may differ only in the order of locals. Any other difference stops the work.
- The standard library and `finch-wisps` compile *without* changes, before the fix runs.
- The [edit suite](../../../stress/README.md#incomplete-editor-input) for unfinished input,
  with and without a type.
- `lint --fix` run a second time changes nothing.

No unsafe code and no runtime code changes, so no proof is needed.

## Plan

1. **Tuples in conditions.** Syntax tree, parser, checks, editor, guide, and the 33 places
   in the library. It does not need the other steps. *Small.*
2. **Wrapping at known types.** The marked hints come first, then `convert`, literals and
   defaults. Go on only if the unchanged library compiles and no message in the
   existing refusal tests gets worse. *Medium. Most of the risk is here.*
3. **Comparisons.** One rule and its messages. *Small.*
4. **The lint and its fix**, then the library, the guide and the examples in one commit of
   automatic changes. Before this step both forms are in use, so 2 to 4 should land together
   in one release. *Medium.*

The sizes are guesses from reading the code. We built no prototype.

## Unresolved questions

67. **May `if let`, `guard let` and `while let` take a tuple of names apart?** *Recommended:
    yes*, with names, `_` and nested tuples only.
68. **Does a value become `.some(value)` where `T?` is known, one layer deep?**
    *Recommended: yes*, and never for a value that is an optional, for a case with a leading
    dot, or for a type that comes from a neighbor.
69. **If 68 is yes: does `x == 3` work for `x: Int?`?** *Recommended: yes*, for `==` and `!=`,
    with the optional on the left. `<` stays refused.
70. **If 68 is yes: does a default lint remove a `.some` that is not needed?** *Recommended:
    yes*, with an automatic fix. Without it Finch has two spellings for good.

## Future possibilities

- Cases with a leading dot could be allowed for enums that have no case `none` or `some`.
  That is 53 more places in the library.
- Struct patterns would extend `let` and conditions in the same way.

## What was checked

**Ran**, on macOS arm64 with `finchc` 0.1.0 built from `2704fca6`: every example marked
`finch` or `compile_fail`, every message quoted as today's, and small programs for most rows
in *Each case*. We did not run the row for `Self.Item`. We ran the Swift statements about
`cached`, `z ?? 7`, `.none`, `d["x"] = nil` and `if let (a, b)` with Swift 6.4.2.

### How we counted

A script split the files into tokens, so comments and text do not count. A plain search finds
1712 and 1153. Whatever follows `case` up to `=>`, `=` or `if` is a pattern. Tests are
`*_tests.finch`, folders named `tests` and functions with `@Test`. The other rows come from
the token before `.some`. The script knows no types. So "up to 911" leaves out cases with a
leading dot, `.some(nil)` and `.some(.some(...))`, but not calls where the type comes
from a neighbor. The rows for `.0` and for a second `let` are a text search over the 12
lines after a condition, and a few hits may be something else.

**Read only:** the type checker, the parser, the history, and the linked pages. We did not run
the Rust and Zig examples, or C#, Kotlin, OCaml and TypeScript.

**A guess:** the sizes in the plan, that MIR will be identical, and that the marked hints are
the hard part. We measured neither compile time nor whether new users stumble less.

## References

- [Optionals in the guide](../../../guide/src/enums-and-matching.md#optionals-t),
  [helpers for optionals](../../../guide/src/stdlib/option-and-result.md)
- [Optionals in f-strings](../closed/one-string-interpolation.md#optionals)
- [Typed failures in the design book](../../../book/errors.md)
