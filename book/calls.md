# Calls, files, and visibility

Use one declaration to describe how callers read a call and how the
implementation refers to each argument.

```finch
func doTheThing(withCollection items: [Int]) -> Int {
    return items.count
}

func contains(_ items: [Int], value: Int) -> Bool {
    return items.contains(value)
}

let arr = [19, 23]
let size = doTheThing(withCollection: arr)
let found = contains(arr, value: 23)
```

| Parameter declaration | Required at the call | Local binding |
| --- | --- | --- |
| `value: Int` | `value: 23` | `value` |
| `withCollection items: [Int]` | `withCollection: arr` | `items` |
| `_ items: [Int]` | `arr` | `items` |

The caller cannot opt out of a label. **Reject** `doTheThing(arr)`,
`doTheThing(items: arr)`, and `contains(items: arr, value: 23)`.
Diagnose the expected label at the argument and show the declaration.
Use the same rules for methods, trait requirements and functions from
[the prelude](prelude.md). The argument to `print(42)` is unlabeled,
as is the payload in `.some(42)`. Memberwise construction names the
fields.

A scope argument follows the same rule. If a source declares only
`cursor(in:)`, call `source.cursor(in: scope)`. The compiler can supply
a [loop's own scope](iteration.md#where-the-loop-scope-comes-from) when
lowering `for`. That scope is unavailable to ordinary call resolution.

## A function name includes its labels

```finch
func find(byID id: Int) -> User? { users[id] }
func find(byName name: String) -> User? { names[name] }

let first = find(byID: 7)
let second = find(byName: "Pia")
```

Resolve `find(byID:)` and `find(byName:)` as distinct names. Use the
base name and ordered external labels, including `_` positions. Reject
a second `find(byID:)` even if the argument type or return type differs.
Check types only after selecting a single declaration. Renaming an
internal parameter never creates a distinct function.

Evaluate the arguments once from left to right in declaration order.
A trait implementation preserves the external labels of its requirement.
Store each label in the module summary. A label change invalidates
callers. Include it in symbol identity while passing only values in the
machine calling convention.

## Defaults and trailing closures

Defaults are [constant expressions](everyday.md#immutable-bindings-and-compile-time-values).
The following example defines `retry` in the caller's module.
A call can end with one or more closure arguments outside the
parentheses. Write the first block without a label. Write every later
block with its external label and a colon, in declaration order.
Omit empty parentheses when the blocks supply all remaining arguments.

```finch
func retry<T, E>(attempts: Int = 3, _ work: () -> Result<T, E>,
                 when shouldRetry: (E) -> Bool) -> Result<T, E> {
    var attempt = 1
    while true {
        let result = work()
        if attempt >= attempts { return result }
        let again = match result {
            case .ok(_) => false
            case let .err(reason) => shouldRetry(reason)
        }
        if !again { return result }
        pauseWithJitter(attempt)
        attempt += 1
    }
}

let page = retry(attempts: 3) {
    fetchPage(id)
} when: { error in
    error.isTransient
}
```

Here `fetchPage` returns `Result<Page, ReadError>`. The first block
supplies `_ work`. The second supplies `when shouldRetry` and takes a
`ReadError`. The caller can also use `retry { ... } when: { ... }` for
the default budget. This example always makes at least one attempt.
The [retry policy](patterns-reliability.md#retry) decides whether to
invoke either closure again. Creating both closures does not run them.

### Matching the blocks

1. Parse the parenthesized arguments and trailing blocks as one call.
   After the first block, a label followed by a colon and a block
   continues the call. Keep the source span of each label and block.
2. Match a consecutive suffix of closure parameters. The first uses
   declaration-side `_`. Each subsequent parameter needs a distinct
   external label. Keep earlier arguments in their usual positions.
   A single block such as `items.map { item in item.id }` follows the
   same rule. A named function value can be passed as an ordinary
   argument.
3. Resolve by base name and ordered labels before checking bodies.
   The example selects `retry(attempts:_:when:)`. Reject overlapping
   callable label sequences after omitting defaults.
   Infer each closure's types from the selected signature, including
   any generic constraints from the other arguments.

**Reject** `retry { fetchPage(id) } { error in error.isTransient }`.
Diagnose the missing `when:` at the second opening brace. Reject a
misspelled, repeated or out-of-order label at that label. The
[three-block import](patterns-behavior.md#template-method) exercises
ordering. A closure body cannot rescue a mismatched call.

Apply [capture checks](closures.md) independently to each closure.
Labels do not imply parallelism, lifetime, or invocation order.
For example, the compiler recognizes the [`scoped` operation](scoped.md)
by its [standard library declaration](scoped.md#where-scoped-comes-from).
A parameter named `onExit` in an ordinary library
function has no special behavior.

### Braces in control flow

In an `if` or `while` condition, a `for` source or a `match` subject,
the first opening brace at the outermost expression level starts the
body. In `if ready() { start() }` the block belongs to `if`, regardless
of the signature of `ready`. Inside parentheses, ordinary call rules
apply. Put the closure inside the argument list or group the whole call.

```finch
if users.contains({ user in user.active }) {
    print("found")
}
if (users.contains { user in user.active }) {
    print("found")
}
```

Assume `contains(_:)` tests whether any user satisfies its predicate.
With one active user, expect two lines reading `found`. With none,
expect no output.

**Reject** `if users.contains { user in user.active } { print("found") }`.
The parser treats the first block as the body, where `user in` cannot
start a statement. Suggest either parenthesized form above. A second
block or a line break never changes the meaning of the first brace.

### Default arguments and copying

The compiler checks [synthesized `copy`](construction.md#synthesized-copy)
against one ordered list of field labels. Each label can be omitted.
Fill gaps from the receiver during construction. This needs neither
runtime default expressions in ordinary functions nor a separate
overload for each subset. Apply the same overlap check to declared
methods. For `User`, a second `copy(active:)` would be ambiguous.

## Visibility is explicit

One directory is one module. All its `.finch` source files share the
module's private scope. A subdirectory is a separate module. Use `pub`
to expose a declaration to importers. Private declarations never become
visible solely because two directories share a package.

Collect a single declaration table per directory, then check independent
bodies in parallel. This avoids a separate per-file visibility model.
Only changes to exported facts and dependencies should invalidate
importers. Measure clean and incremental builds before claiming a speed
advantage over file-private visibility.

```finch
// scores/model.finch
pub struct Score {
    pub let points: Int
    let source: String
}

// scores/read.finch
pub func readScore(for id: Int) -> Score? {
    return lookup(id)
}

func lookup(_ id: Int) -> Score? {
    return cache.find(id)
}
```

```finch
// Another module
import scores

let score = scores.readScore(for: 7)
```

The caller can read `points` after unwrapping. **Reject** access to
`source` or `scores.lookup`. A public type does not export all its
fields or methods. Check public signatures for private types, including
nested generic arguments.

Here `source` is private and required. In the importer, **reject**
`scores.Score(points: 10)` and, after unwrapping `score`,
`score.copy(points: 20)`. Adding `= "manual"` to `source` automatically makes
[construction and `copy` public](construction.md#exporting-a-plain-record).
In that version, fresh construction uses `"manual"` and copying
preserves the existing source. Neither call accepts `source:` from
an importer. A change to a private field's default can therefore
change the module's public API.

Trait requirements share the trait's visibility. A conformance between
exported types must be visible to the coherence checker.

File names carry no language semantics. Moving an implementation to
another file in the module changes neither its visibility nor the type
it belongs to. No plus-sign naming convention, special entry filename,
or source order controls discovery. Locate the entry function by its
signature in the executable target. It can stay private.
