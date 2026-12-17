# Everyday Finch

Use Swift's everyday syntax where it fits Finch's existing rules. The
examples below are editable defaults for the design. Keep explicit
labels, typed failures, immutable struct receivers, and scoped tasks.

## Immutable bindings and compile-time values

`let` fixes a binding once initialized. A local initializer can read
input, allocate memory, or wait for a socket. [Module bindings](state.md)
have stricter startup rules. A hypothetical `const` would
require evaluation during compilation. A compiler optimization that
folds an expression gives no such source-level guarantee.

```finch
let batchSize = 8 * 4

func start() {
    let port = readPort()
    listen(on: port)
}

func fetch(limit: Int = batchSize) -> [Record] {
    readRecords(limit: limit)
}
```

**Proposed default.** Keep `let` and `var`. Require a constant expression
where needed, starting with default arguments. In this example
`batchSize` is a visible module binding and `port` is a local in startup
code. Evaluate literals, acyclic references to constant-valued bindings,
and checked built-in arithmetic during compilation. Reject a default using
`readPort()` or a `var`. Diagnose overflow at the expression. Revisit
`const` if public APIs need a promise of compile-time availability.

## Expressions and closures

Use newlines to separate statements. A single-expression function or
closure body returns its expression implicitly. Use explicit `return`
in multi-statement bodies. An implicit return still has to produce the
declared type, including an explicit `.ok` or `.err` when constructing
a result.

```finch
func twice(_ n: Int) -> Int { n * 2 }

let values = [1, 2, 3]
let doubled = values.map { value in twice(value) }
let (first, last) = (doubled[0], doubled[2])
let label = "Range: \(first) to \(last)"
```

Infer closure parameter types from the expected function type.
One or more closures can [trail a call](calls.md#defaults-and-trailing-closures).
Leave the first block unlabeled and label every later block in order.

```finch
// Using the retry helper defined in the calls chapter
let page = retry {
    fetchPage(id)
} when: { error in
    error.isTransient
}
```

Evaluate supplied arguments once in source order. Default arguments
are compile-time constants. The callee controls when and how often
each block runs. The same [capture checks](closures.md) apply to each.

## Function values, tuples, and variadics

Use [Swift's function conventions](https://github.com/swiftlang/swift-book/blob/main/TSPL.docc/LanguageGuide/Functions.md)
as a starting point. Return a labeled tuple for a small group of related
values. Destructuring binds by position. Evaluate the entire right side
before assigning any of the destinations.

```finch
func bounds(_ a: Int, _ b: Int) -> (low: Int, high: Int) {
    if a <= b { return (low: a, high: b) }
    return (low: b, high: a)
}

let span = bounds(9, 2)
let (minimum, maximum) = span
var left = span.low
var right = span.high
(left, right) = (right, left)
```

Select a method by its complete label sequence. For example,
`let lookup = cache.lookup(for:)` binds a receiver and selects that
method. An ordinary function value of type `(Int) -> Profile?` takes a
positional argument, as in `lookup(42)`. Direct method calls keep their
labels. A bound class method keeps its receiver alive. A bound struct
method captures a snapshot. Apply the usual escape and ownership checks.

Try a single final variadic parameter, as in
`func sumAll(_ values: Int...) -> Int`. The body sees a read-only array
binding. Accept zero or more arguments. Reject another declaration
whose callable label sequences overlap, even if its types differ.

## Collections and iteration

Arrays and dictionaries are copy-on-write values. Tuples group values
and support destructuring. Dictionary lookup returns `V?`. A stored
zero, false, or empty collection is a present value. If the payload
itself is optional, preserve the distinction between a missing key and
a present key containing `nil`.

```finch
let limits = ["local": 4, "remote": 8]
let limit = limits["local"] ?? 1

for index in 0..<limit {
    print(index)
}
```

`0..<4` visits 0 through 3. `0...4` also visits 4. Each `for ... in`
over a collection obtains a fresh [cursor class](iteration.md).
Its `next()` returns an item or `nil` on exhaustion. A present optional
item can itself be `nil`. Do not assume dictionary iteration order.

Use `[1, 2, 3]` and `["local": 4]` for literals. Empty `[]` and `[:]`
need a contextual type. Start with `map`, `filter`, and `compactMap`
for transformations. Use a loop when the body needs `break`, `continue`,
or early return. Defer a separate comprehension syntax.

### Dictionary writes and removal

Subscript assignment takes a `V` and inserts or replaces one entry.
Lookup returns `V?`. Only lookup adds the outer optional for presence.

```finch
var scores: [String: Int?] = [:]
scores["Ada"] = .some(42)
let saved = scores
scores["Ada"] = nil
let present = scores["Ada"]
scores = scores.removing("Ada")
let absent = scores["Ada"]
```

Expect `present` to be `.some(nil)` and `absent` to be `.none`.
The saved dictionary still returns `.some(.some(42))`.
Like [appending to an array](construction.md#boxing-and-storage-reuse),
`removing(_:)` returns a replacement. Removing a missing key leaves
the contents unchanged.

**Reject** `counts["Ada"] = nil` for a writable `[String: Int]`.
The entry requires an `Int`. To delete it, use
`counts = counts.removing("Ada")`.

## Unordered enumeration

**Decision.** Dictionary and set traversal promise no particular order.
An unchanged collection may appear stable in tests. Code cannot rely
on insertion order, sorted order or identical traversal across runs.
The implementation need not shuffle items. For deterministic output,
sort keys or elements explicitly using the desired comparison.

```finch
let scores = ["Rae": 3, "Sam": 5]
for (name, score) in scores {
    print(name)
}
```

Both names appear once. Either may appear first. Test dictionary
entries by key and sets by membership. Arrays still traverse by index.

## Computed properties

Use a [read-only computed property](https://github.com/swiftlang/swift-book/blob/main/TSPL.docc/LanguageGuide/Properties.md#computed-properties)
for a cheap derived value. Store no extra field.

```finch
struct Rectangle {
    let width: Int
    let height: Int
    var area: Int { self.width * self.height }
}
```

Here `var` introduces a computed property. Without a setter, assignment
to `area` fails. Omit computed properties from memberwise construction,
`copy`, and synthesized encoding. Keep expensive, fallible, or parking
operations as methods by convention. Defer setters and observers.

## UTF-8 only

Every Finch string contains valid UTF-8. Use a byte array for arbitrary
data. A decoding operation that can fail returns a typed result. Raw
bytes obtained from Rust require the same validation. Interpolation
converts each embedded expression to text once, left to right.

Start with [Swift string delimiters](https://github.com/swiftlang/swift-book/blob/main/TSPL.docc/LanguageGuide/StringsAndCharacters.md).
Use three quotes for multiple lines. The closing delimiter sets the
indentation removed from each line. With a hash delimiter, escapes and
interpolation require the same number of hashes after the backslash.

```finch
let name = "Finch"
let welcome = """
    Hello, \(name)
    Ready.
    """
let pattern = #"\d+\.finch"#
let quoted = #"The name is "\#(name)"."#
```

Use `\(value)` for ordinary display. Keep formatting policy such as
precision in library calls. Use a [debug description](reflection.md)
explicitly when diagnostic output is wanted.

### Which strings are equal?

**Decision.** Compare and hash the exact UTF-8 bytes of a `String`.
Preserve the original spelling during decoding, concatenation and
calls to Rust. Normalize explicitly when a domain treats equivalent
spellings as the same key.

Consider two ways to spell the last letter in `café`. The first uses
a single Unicode scalar. The second adds a combining accent to `e`.
Both display as `é`.

```finch
let a = "\u{E9}"
let b = "e\u{301}"
let labels = [a: "saved"]

print(a == b)
print(labels[b] ?? "missing")
```

Expect `false` then `missing`. The keys have different bytes. A dictionary
can hold both entries. For a name lookup, normalize the key on both
insertion and lookup. Keep the original spelling as the display value.

```finch
let names = [a.normalized(.nfc): a]
print(names[b.normalized(.nfc)] ?? "missing")
```

Expect `é`. Unicode Normalization Form C (NFC) gives equivalent
spellings a common representation. Case differences still matter.
Normalizing on every write would lose the original bytes and require
work at concatenation boundaries. See [the comparison](comparisons.md#string-equality-and-character-boundaries).

### What is one character?

**Decision.** Ordinary iteration, `count` and `prefix` use extended
grapheme clusters. These approximate the
characters a reader perceives. Use separate views for Unicode
scalars and UTF-8 bytes. No operation here measures screen width.

```finch
let text = "e\u{301}👩🏽‍💻"
print(text.count)
print(text.scalars.count)
print(text.utf8.count)

for character in text {
    print(character)
}
```

Expect `2`, `6` and `18`, then `é` and `👩🏽‍💻` on separate lines.
Each [iteration](iteration.md) yields a `String` containing one complete
cluster with its original bytes. For example, `text.prefix(1)` has
three bytes and compares equal to `"e\u{301}"`. It compares unequal
to `"\u{E9}"` even though both prefixes would look the same.

| Expression | Meaning | Cost to plan for |
| --- | --- | --- |
| `text.count` | Number of grapheme clusters | May scan the whole string |
| `text.prefix(1)` | First cluster, including its accent | Scan to the boundary |
| `text.scalars.count` | Number of Unicode scalar values | May scan the whole string |
| `text.utf8.count` | Stored byte length | Constant time |
| `text.utf8[0]` | First byte as `UInt8` | Constant time with a bounds check |

**Reject** `text[0]` and `text[0..<1]`. A byte can be part of a
scalar and a scalar can be part of a cluster. Repeatedly searching
from the beginning for the next cluster can make a loop quadratic.
Use a single traversal.

### Slicing at a byte offset

A parser or a Rust wrapper can return byte offsets. Use
`slice(utf8:)` with a half-open byte range. It returns `String?`.
Require ordered, in-bounds endpoints at UTF-8 scalar boundaries.
Invalid endpoints yield `nil`. Empty ranges at valid boundaries
yield the empty string.

```finch
let word = "e\u{301}"
print(word.prefix(1))
print(word.slice(utf8: 0..<1) ?? "invalid")
print(word.slice(utf8: 0..<2) ?? "invalid")
```

Expect `é`, `e` and `invalid`. Offset 1 separates the base from its
accent. Offset 2 lands inside the accent's encoding. Use `prefix`
for a display label and the checked byte range for a parser span.
Keep operations that return arbitrary byte sequences on the byte view.

## Integer arithmetic

Use a signed 64-bit `Int` on all supported platforms. Numeric conversions
are explicit. Default arithmetic traps on overflow in every build mode.
Adopt the [Swift wrapping operators](https://github.com/swiftlang/swift-book/blob/main/TSPL.docc/LanguageGuide/AdvancedOperators.md)
for deliberate modular arithmetic.

| Operation | Trap on overflow | Wrap | Return `nil` | Saturate |
| --- | --- | --- | --- | --- |
| Add | `a + b` | `a &+ b` | `a.checkedAdd(b)` | `a.saturatingAdd(b)` |
| Subtract | `a - b` | `a &- b` | `a.checkedSubtract(b)` | `a.saturatingSubtract(b)` |
| Multiply | `a * b` | `a &* b` | `a.checkedMultiply(b)` | `a.saturatingMultiply(b)` |

```finch
let max: UInt8 = 255
let next = max &+ 1
let previous = next &- 1
let product = max &* 2
```

The three results are 0, 255, and 254. The corresponding ordinary
operations would trap. Keep the low bits at the operand width for
wrapping operations. Apply the same rules in constant folding and native
execution. Wrapping does not disable bounds checks or change ARC counts.

### Recovering from overflow

**Decision.** For a fixed-width integer type `T`, each standard
library method takes one unlabeled argument of the same type.
The checked methods return `T?`. They yield `.some(result)` if the
mathematical result fits and `nil` otherwise. Evaluate each operand
once. The arithmetic itself never traps on overflow in these methods.

```finch
func byteCount(_ count: Int, width: Int, header: Int) -> Int? {
    guard let payload = count.checkedMultiply(width) else { return nil }
    return payload.checkedAdd(header)
}
```

For nonnegative inputs, `byteCount(10, width: 4, header: 2)` gives
`.some(42)`. Either step can return `nil`. **Reject**
`let size: Int = count.checkedMultiply(width)` because the caller must
handle the optional. Check domain constraints such as nonnegative
lengths separately.

### Saturating at an integer limit

Use a saturating method when the nearest representable value is
the intended answer. It returns `T` directly. Clamp an exact result
below the minimum to the minimum and one above the maximum to the
maximum. In-range results are unchanged.

```finch
let brightness: UInt8 = 240
let brighter = brightness.saturatingAdd(30)
let darker = brightness.saturatingSubtract(250)
let doubled = brightness.saturatingMultiply(2)
```

Expect 255, 0 and 255. For signed `Int`, multiplying the minimum by
−1 saturates at the maximum. **Reject** passing an `Int` variable
to `brightness.saturatingAdd`. Convert it explicitly to `UInt8`.

Saturation applies at each call. Starting at the maximum, adding 1
then subtracting 1 ends one below the maximum. Reversing those calls
returns the maximum. Take care when [combining parallel results](closures.md#crossing-a-task-boundary).

## Operators and derived behavior

Limit operator implementations to predefined traits. Do not add custom
operator tokens, precedence rules, or type-based overload search.
Derive equality and hashing for value types when all fields and enum
payloads support them. Compare the active case as well as the payload.
Equal values must hash equally. Define class identity and mutable-key
behavior before exposing classes as dictionary keys.

## Documentation, platform checks, and tests

Attach `///` documentation to the next declaration. Use `#if`, `#elseif`,
`#else`, and `#endif` for compile-time target checks. Start with
`os(macOS)`, `os(Linux)`, `arch(arm64)`, and `arch(x86_64)`. Diagnose
unknown conditions. Type-check active declarations for each supported
target. Avoid target-specific filenames.

```finch
/// Returns twice the input using checked arithmetic.
func doubled(_ value: Int) -> Int { value * 2 }

@Test
func doublesAnInteger() {
    #expect(doubled(21) == 42)
}
```

Try ordinary test functions marked `@Test` and a built-in `#expect`
that evaluates its expression once and reports the source location.
Give each test an isolated root scope. These two forms require no
general macro system. Keep production assertions separate from test
expectations. The [prelude checks](prelude.md#printing-and-checks)
are ordinary calls. A false `assert(condition)` traps in debug builds.
A false `precondition(condition)` traps in every build. Test evaluating
the argument once in either build. Keep required effects outside checks.
