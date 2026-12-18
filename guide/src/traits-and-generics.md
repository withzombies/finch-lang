# Traits, Generics, and Existentials

Traits let you describe shared capabilities across unrelated types. Finch combines static generics (monomorphized for speed) with explicit dynamic existentials (`any Trait`) when you need heterogeneous collections.

## Declaring and implementing traits

Declare a `trait` with required method signatures and optional default method implementations:

```finch
pub trait Scored {
    func points() -> Int

    func label() -> String {
        "\(self.points()) points"
    }
}
```

Implement a trait for a type with `impl Trait for Type`. Any method whose signature matches a default method replaces that default:

```finch
# pub trait Scored {
#     func points() -> Int
#     func label() -> String { "\(self.points()) points" }
# }
pub struct Bonus {
    pub let amount: Int
}

impl Scored for Bonus {
    func points() -> Int {
        self.amount
    }
}

pub struct Medal {
    pub let name: String
    pub let value: Int
}

impl Scored for Medal {
    func points() -> Int { self.value }
    func label() -> String { self.name }
}
```

Here `Bonus` inherits `label()` from `Scored` (`"21 points"`), while `Medal` overrides `label()` to return `self.name`.

### Static trait methods

Traits can also declare `static func` methods that return `Self` — used by `Default` (`static func defaultValue() -> Self`) and `Decode` (`static func decode<D: Decoder>(from decoder: D) -> Result<Self, DecodeError>`):

```finch
pub trait Parseable {
    static func parse(_ text: String) -> Self?
}

func parseOrDefault<T: Parseable & Default>(_ text: String) -> T {
    T.parse(text) ?? T.defaultValue()
}
```

## Generics and inline bounds

Declare named generic parameters inside `<...>` and place direct trait bounds inline:

```finch
# pub trait Scored {
#     func points() -> Int
# }
func twice<T: Scored>(_ item: T) -> Int {
    item.points() + item.points()
}

func describeAndCompare<T: Equatable & Debug>(_ a: T, _ b: T) -> String {
    if a == b {
        return "equal: \(a.debugDescription())"
    }
    return "different: \(a.debugDescription()) vs \(b.debugDescription())"
}
```

Generic `struct` and `enum` types work the same way:

```finch
pub struct Box<T: Equatable>: Equatable {
    pub let value: T
}
```

### Explicit type arguments on static calls

When constructing an empty generic container or calling a static factory where the element type cannot be inferred from arguments, you can supply `<TypeArgs>` directly on the right-hand side instead of repeating the type name on the `let` binding:

```finch
import sync

func main() {
    let seen = sync.ConcurrentSet<String>.new()
    let index = sync.ConcurrentMap<String, Int>.new()
    _ = seen.insert("/tmp")
    _ = index.set("hits", 1)
    assert(seen.contains("/tmp"))
    assert(index.get("hits") == .some(1))
}
```

Wrong type-argument arity or unsatisfied bounds (such as passing a non-`Send` `class` to `sync.ConcurrentSet`) are rejected at compile time.

## Associated types and `where` clauses

When a trait determines an output type per implementing type — rather than letting each caller pick a type — declare an `associatedtype`:

```finch
pub trait Cursor {
    associatedtype Item
    func next() -> Self.Item?
}

pub trait Iterable {
    associatedtype Iter: Cursor
    func cursor(in scope: Scope) -> Self.Iter
}
```

When you implement the trait, you do not need to repeat `typealias Item = ...` — the compiler infers associated type bindings directly from your `impl` method signatures:

```finch
class ScoreCursor {
    let values: [Int]
    var index: Int
}

impl Cursor for ScoreCursor {
    func next() -> Int? {
        if self.index >= self.values.count {
            return nil
        }
        let value = self.values[self.index]
        self.index += 1
        return .some(value)
    }
}

struct Scores {
    let values: [Int]
}

impl Iterable for Scores {
    func cursor(in scope: Scope) -> ScoreCursor {
        let _ = scope
        return ScoreCursor(values: self.values, index: 0)
    }
}
```

Keep direct bounds inline (`<C: Iterable>`) and reserve `where` clauses for **associated type equalities and bounds**:

```finch
func sumIterable<C: Iterable>(_ items: C) -> Int where C.Iter.Item == Int {
    var total = 0
    for item in items {
        total += item
    }
    return total
}
```

## Coherence, one-field wrappers, and `typealias`

A module may implement a local trait for any type, or implement a foreign trait for a **local** type (avoiding conflicting orphan implementations across packages).

When you need a distinct domain type or a custom trait conformance around an existing type, define a **one-field struct** and forward the methods you want. Finch has no `newtype` keyword:

```finch
pub struct UserId: Equatable, Hashable, Debug {
    pub let raw: Int
}
```

When you only want a shorter synonym for an existing type (without creating a new nominal type or new coherence identity), use `typealias`:

```finch
pub typealias ScoreTable = Dictionary<String, Int>
```

The standard library uses `pub typealias Map<K, V> = Dictionary<K, V>` in exactly this way.

## Dynamic dispatch with `any Trait`

Generic functions (`func twice<T: Scored>(_ item: T)`) specialize for a single concrete type per call. When you need to store different implementing types in the same variable or array, use an explicit existential type written `any Trait`:

```finch
# pub trait Scored {
#     func points() -> Int
# }
# pub struct Bonus { pub let amount: Int }
# impl Scored for Bonus { func points() -> Int { self.amount } }
# pub struct Medal { pub let name: String; pub let value: Int }
# impl Scored for Medal { func points() -> Int { self.value } }
func totalPoints(_ items: [any Scored]) -> Int {
    var sum = 0
    for item in items {
        sum += item.points()
    }
    return sum
}

func main() {
    let awards: [any Scored] = [
        Bonus(amount: 20),
        Medal(name: "Gold", value: 50),
    ]
    print(totalPoints(awards)) // 70
}
```

Combine bounds on existentials with `&`, such as `any Scored & Send` when passing existential values across tasks.

## Compiler-synthesized conformances

You can request automatic compiler synthesis for standard traits directly in the header of a `struct` or `enum`:

```finch
pub struct Point: Equatable, Hashable, Debug {
    pub let x: Int
    pub let y: Int
}
```

Supported synthesized traits include `Equatable`, `Hashable`, `Debug`, `Encode`, and `Decode` (see [JSON Codecs and Importing Rust Crates](json-and-rust-interop.md) for codec synthesis).

Key synthesis rules:

- **Includes all stored fields** (public and private).
- **Custom implementation?** Simply omit that trait from the type header and write an explicit `impl Trait for Type` block instead. Empty `impl` blocks never trigger synthesis.
- **Core standard library traits** you will implement or derive frequently:
  - `Equatable` (`equals(_:) -> Bool`, powers `==` and `!=`)
  - `Hashable: Equatable` (`hash(into: Hasher)`)
  - `Comparable: Equatable` (`compare(to:) -> Ordering`, powers `<`, `<=`, `>`, `>=`, and `.sorted()`)
  - `Display` (`description() -> String`)
  - `Debug` (`debugDescription() -> String`)
  - `Default` (`static func defaultValue() -> Self`)

See [Prelude & Core Traits](stdlib/prelude.md) for the complete signatures of every standard library trait and trait utility.

Next, learn how to organize larger Finch programs across directories, packages, and multi-crate workspaces in [Modules, Packages, and Workspaces](modules-and-workspaces.md).
