# RFC — Remove `"\(value)"` and keep f-strings

**Status** — Implemented. See [Using `print` and f-strings](../../../guide/src/printing-and-formatting.md).
*Today* and the examples of the old form describe the compiler at `91738a1`
(December 2026), before the change.

## Summary

Remove `\(value)` from ordinary strings. An f-string becomes the only way to
put a value inside text:

| Today | After |
| --- | --- |
| `"Hello, \(name)"` | `f"Hello, {name}"` |
| `"\(user.id): \(user.name)"` | `f"{user.id}: {user.name}"` |
| `"{\"id\": \(id)}"` | `f"{{\"id\": {id}}}"` |
| `"items: \([1, 2])"` | `f"items: {[1, 2]!r}"` |

A string without the `f` prefix would always mean exactly what it says.

## Motivation

### It can print the wrong thing without an error

`"\(value)"` accepts any type. When a type has no text form, it prints the
type's name:

```finch,ignore
struct Money { let cents: Int }
class Counter { let start: Int = 1 }

func main() {
    precondition("\(Money(cents: 250))" == "Money")
    precondition("\(Counter())" == "Counter")
    precondition("\((1, "a"))" == "(Int, String)")
}
```

The program compiles, and the wrong text reaches a page, a file or a log.
An f-string reports the same mistake at the expression:

```finch,compile_fail
struct Money { let cents: Int }

func main() { print(f"{Money(cents: 250)}") }
```

**Reject** with `E0398`: *f-string expression of type `Money` requires
`Display`*.

This has already caused two bugs:

- The `web_archiver` example builds
  `"digest update failed: \(e)"` from an `IOError`. It prints
  `digest update failed: IOError` and loses the cause.
- The `finch-wisps` merge code wrote type names into documents until a test
  caught it.

### There are two ways to do one thing

The [project rules](../../../AGENTS.md) prefer one spelling per operation.
Readers now need to know both forms, and the two disagree. For an optional
holding 3, `"\(o)"` gives `3` and `f"{o!r}"` gives `some(3)`. Only f-strings
can set a width, a precision or a debug form, so changing `"\(cost)"` to show
two decimal places means rewriting the whole string.

## Guide-level explanation

Put `f` before a string to insert values. Write each one in braces.

```finch
func main() {
    let name = "Wren"
    let cost = 2.5
    print(f"{name} owes {cost:.2f}")
}
```

- A value needs a `Display` form. Use `!r` to show the debug form of an
  array, an optional or any `Debug` type.
- Write `{{` and `}}` for literal braces.
- Without the `f`, braces are ordinary characters.

### Optionals

**Decided:** an optional has only a debug form. An f-string accepts it with
`!r` or `=`, and rejects it otherwise. A missing value then cannot put `nil`
in a page or a file by accident. F-strings already follow this rule.

```finch,compile_fail
func main() {
    let nickname: String? = nil
    print(f"Hello, {nickname}")
}
```

**Reject** with `E0398`: *f-string expression of type `String?` requires
`Display`*. Say what a missing value should look like, or ask for the debug
form:

```finch
func main() {
    let nickname: String? = nil
    precondition(f"Hello, {nickname ?? "friend"}" == "Hello, friend")
    precondition(f"{nickname!r}" == "nil")
    precondition(f"{nickname=}" == "nickname=nil")

    let retries: Int? = .some(3)
    precondition(f"{retries!r}" == "some(3)")
}
```

### An error for the old form

Someone who writes the old form gets the new one back:

```text
error[E0014]: `\(` does not insert a value
 --> main.finch:3:19
  |
3 |     print("Hello, \(name)")
  |                   ^^^^^^^ use an f-string
  |
  = help: write `f"Hello, {name}"`
```

## Reference-level explanation

1. The lexer rejects `\(` in ordinary and multiline strings with `E0014`,
   as it already does inside an f-string. It still reads to the matching
   parenthesis, so one mistake gives one error.
2. `\#(` in a `#"..."#` string is rejected in the same way. A plain `\(` in a
   raw string stays literal text.
3. Remove the type-name fallback and the untyped interpolation part from the
   syntax tree and later stages. F-strings share the builder and keep it.
4. `\(` stays reserved. It never becomes literal text, because an old program
   would then compile and print its own source.
5. The formatter, language server and editor grammars drop the old form.

Performance should not change, since both forms use the same builder. Check
this rather than assume it.

### Migration

**What happened.** The old form was removed in one step, without the lint or
a transition period. A script converted the repository. It added the `f`,
doubled literal braces and listed what it could not convert. Comparing syntax
trees before and after showed that every other string kept its exact parts.
The text below is the plan as proposed.

`finch lint --fix` would rewrite each string:

1. Add the `f` prefix and change `\(expr)` to `{expr}`.
2. Double any literal brace in the string.
3. Add `!r` when the type has `Debug` but not `Display`.
4. Leave an optional or a type with neither form for a person, and say why.
   The text would change, so the tool should not guess.

The tool has to run on a compiler that still accepts the old form. That
gives this order:

1. Make a value with no `Display` form an error in `"\(value)"`. This ends
   the silent failures at once.
2. Add the lint and its fix. Convert the repository and `finch-wisps`.
3. Remove the old form before 1.0.

### How much code changes

A temporary compiler applied the f-string rule to the old form. A text scan
counted the strings that use it.

| Code | Files | Strings | With literal braces |
| --- | --- | --- | --- |
| Standard library | 131 | 581 | 7 |
| Examples | 37 | 322 | 3 |
| Stress programs | 37 | 104 | 3 |
| `finch-wisps` | 39 | 92 | 10 |
| **Total** | **244** | **1,099** | **23** |

Only **8 values** in all of this code lack a `Display` form. Seven are in
tests of the fallback itself. The eighth is the `web_archiver` bug above.
Some stress files cannot be checked alone, so treat 8 as a close lower bound.
The guide also has about 100 uses to update.

## Drawbacks

- Every existing Finch program with interpolation has to change.
- Swift programmers lose a familiar form. The error shows them the new one.
- Text with many braces, such as JSON or CSS, gets harder to read. Use the
  `json` module for JSON, or keep the fixed text in a plain string.
- Forgetting the `f` prints `{name}` as written, and the compiler accepts it.
  A lint could warn when `name` is in scope, but some templates mean it.
- There is no raw f-string. No Finch file here uses `\#(`, but a regular
  expression with a value in it would need `+` or `join`.

## Rationale and alternatives

**Only require `Display` in the old form.** This fixes the silent bugs with
almost no migration, and is step 1 above. It still leaves two forms.

**Warn and keep both.** Nothing breaks. The wrong text still ships whenever
someone ignores the warning.

**Remove f-strings instead.** `\(value)` would then need its own syntax for
width, precision and debug output. F-strings already have one.

**Make every string an f-string.** This drops the prefix, but braces in
existing strings would change meaning without an error.

## Prior art

- **Python** added f-strings in 3.6 beside `%` and `str.format`, and kept all
  three. Style guides now have to choose for people.
- **Rust** checks each `{}` in `format!` against `Display` at compile time
  and asks for `{:?}` for debug output. This proposal has the same rule.
- **Swift** uses `\(value)` and accepts any type. It falls back to a
  description of the value, so it shows more than a type name.
- **JavaScript** marks interpolation with a different quote. An object
  without a text form prints `[object Object]`, the failure described here.

## Unresolved questions

1. Is a raw f-string needed first?
2. Should the missing-`f` lint be on by default?

## Future possibilities

With one form left, `f"..."` could later accept a type other than `String`,
such as an SQL query that keeps its values separate from its text. That
would need its own RFC.
