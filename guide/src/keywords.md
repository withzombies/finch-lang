# Finch keywords

Use this page to check whether a word can be a name. The
[syntax guide](syntax.md) shows how the pieces fit together in programs.

Finch is case-sensitive. `self` means the current value and `Self` names a
type. A name can start with an alphabetic character or `_` and continue
with letters, numbers and underscores. `_count` is a name. A single `_`
has special uses.

## Reserved words

These spellings have a fixed meaning. You cannot use one as an ordinary
local name. A few can serve as [argument labels](#argument-labels).

| Word | Where it appears | Meaning |
| --- | --- | --- |
| `_` | `func size(_ text: String)`, `case _`, `_ = read()` | Omit a label, match anything or discard a value. |
| `any` | `any Reader & Send` | Store a value that implements the listed [traits](traits-and-generics.md). |
| `associatedtype` | `associatedtype Item` in a trait | Name a type each implementation supplies. |
| `break` | Inside `for` or `while` | Leave the innermost loop. |
| `case` | `case ready`, `case let .found(x) => x` | Declare an enum alternative or select a [pattern](enums-and-matching.md). |
| `class` | `class Document { var text: String }` | Declare a reference type with shared identity. |
| `continue` | Inside `for` or `while` | Skip the rest of this iteration. |
| `else` | `if … else`, `guard … else` | Choose the alternative or leave the current scope on a failed guard. |
| `enum` | `enum State { case ready }` | Declare a type with a fixed set of alternatives. |
| `false` | `let enabled = false` | The false value of `Bool`. |
| `for` | `for item in items`, `impl Reader for FileReader` | Iterate over a source or name the type implementing a trait. |
| `func` | `func size(_ text: String) -> Int` | Declare a function, method or trait requirement. |
| `guard` | `guard let item else { return }` | Continue only when the conditions hold. |
| `if` | `if ready { start() }`, `case let n if n > 0 => n` | Choose a branch or test a [match guard](enums-and-matching.md#match-guards). |
| `impl` | `impl Document`, `impl Reader for Document` | Define methods or implement a trait. |
| `import` | `import strings` | Bring a [module](modules-and-workspaces.md) into scope. |
| `in` | `for x in xs`, `{ x in x * 2 }` | Introduce a loop's source or separate closure parameters from the body. |
| `init` | `init(_ text: String)` inside `impl` | Define how to construct a value or object. |
| `let` | `let size = 4`, `if let item`, `if let (a, b) = pair()` | Bind names once or unwrap an optional in a condition. |
| `match` | `match n { case 0 => "none" case _ => "some" }` | Select the first matching [pattern and guard](enums-and-matching.md#match-guards). Cover every input. |
| `nil` | `let note: String? = nil` | The absent case of an optional. |
| `par` | `par let page = fetch(url)` | Start a [scoped child task](green-threads.md) and bind its result. |
| `pub` | `pub struct Point`, `pub let x: Int` | Make a declaration visible outside the module. |
| `return` | `return total` | Finish the current function or closure. |
| `self` | `self.text` | Refer to the current instance. |
| `Self` | `static func zero() -> Self` | Refer to the implementing type. |
| `static` | `static func zero() -> Self` | Call the method on a type. |
| `struct` | `struct Point { let x: Int }` | Declare a [value type](structs-and-classes.md). |
| `trait` | `trait Reader { func read() -> String }` | Define capabilities that other types can implement. |
| `true` | `let enabled = true` | The true value of `Bool`. |
| `typealias` | `typealias UserId = UInt64` | Give an existing type another name. |
| `var` | `var total = 0` | Allow reassignment. |
| `weak` | `weak var parent: Node? = nil` | Store a [class reference](structs-and-classes.md#breaking-reference-cycles-with-weak-var) without keeping the target alive. |
| `where` | `where S.Item == Int` | Constrain an [associated type](traits-and-generics.md#associated-types-and-where-clauses). |
| `while` | `while let item = cursor.next()` | Repeat while the condition succeeds. |

## Argument labels

A label tells the caller what an argument means. In `for count: Int`,
the caller writes `for:` and the function body reads `count`. Finch accepts
`any`, `case`, `for`, `import`, `in`, `init`, `par`, `static`, `weak` and `where`
as labels in addition to ordinary names.

```finch
func price(for count: Int) -> Int {
    count * 5
}

func main() {
    precondition(price(for: 3) == 15)
}
```

```finch,compile_fail
func main() {
    let for = 3
    print(for)
}
```

**Reject** `let for = 3` because a local binding needs a name.
Use `let count = 3` and pass it as `price(for: count)`.

You can also see `any` after a dot, as in `values.view().any { n in n > 0 }`
with [`import ranges`](stdlib/ranges.md).

## Contextual words

The parser gives `actor` and `move` special meaning in two positions.
Both remain ordinary names elsewhere.

* **`actor` before a type name** declares a [reference type that takes
  turns](actors-locks-and-cleanup.md#one-turn-per-actor). Below, `actor`
  also names a local variable. Each call runs one complete increment.
  Either call can go first.
* **`move` before a call argument** hands over [exclusive ownership](isolation-and-sending.md).
  Put it after any label, as in `save(document: move draft)`. Use a local
  name or parameter. An ordinary call named `move(x)` has no special effect.

```finch
actor Counter { var count: Int }

impl Counter {
    func next() -> Int {
        self.count += 1
        return self.count
    }
}

func main() {
    let actor = Counter(count: 0)
    par let a = actor.next()
    par let b = actor.next()
    precondition(a + b == 3)
}
```

```finch
class Document { var text: String }

func finish(document: Document) -> String {
    document.text += "!"
    return document.text
}

func main() {
    let draft = Document(text: "Hello")
    par let title = finish(document: move draft)
    precondition(title == "Hello!")
}
```

The child now owns `draft`. Any later use of that reference or an alias
in the parent is an error. The declaration of `finish` needs only `Document`.

## Other spellings you will see

* [`@Test` and `#expect`](testing-formatting-and-editors.md) mark tests and
  check conditions. `@Test import json` makes a module available to tests.
* [`#if`, `#elseif`, `#else` and `#endif`](basics.md#conditional-compilation-with-if)
  select code for a target. Use `os(macOS)`, `os(Linux)`, `arch(arm64)`
  and `arch(x64)` in the conditions.
* The `f` in [`f"{count:04d}"`](strings-and-collections.md#formatting-with-f-strings)
  starts a formatted string only when it touches the opening quote.
* [`scoped` and `withScope`](stdlib/prelude.md) are functions. `onExit:`
  labels a cleanup closure. `Send`, `Drop` and `Debug` are traits.
* `async`, `await`, `try`, `catch`, `throw`, `throws`, `defer` and `sending`
  are available as names. Calls can suspend on their own. Finch uses
  [`Result` and `?`](error-handling.md) for fallible operations and
  `move` at the call site for ownership transfer.
