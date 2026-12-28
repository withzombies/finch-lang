# Traits, Generics, and Existentials

Traits let you describe shared capabilities across unrelated types. Finch combines static generics (monomorphized for speed) with explicit dynamic existentials (`any Trait`) when you need heterogeneous collections.

## Declaring and implementing traits

Declare a `trait` with required method signatures and optional default method implementations:

```finch
pub trait Scored {
    func points() -> Int

    func label() -> String {
        f"{self.points()} points"
    }
}
```

Implement a trait for a type with `impl Trait for Type`. Any method whose signature matches a default method replaces that default:

```finch
# pub trait Scored {
#     func points() -> Int
#     func label() -> String { f"{self.points()} points" }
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

A trait may require another trait. Following those requirements must
eventually stop. **Reject** the cycle below. A type could only meet
either requirement by already meeting the other. Finch points to both
declarations.

```finch,compile_fail
trait Readable: Seekable {}
trait Seekable: Readable {}
```

### Properties in a trait

A trait can require a property. Write it as `var` with a type and no body.
A body makes it a default:

```finch
trait Sized {
    var count: Int
    var isEmpty: Bool { self.count == 0 }
}

struct Shelf { let count: Int }
impl Sized for Shelf {}

impl<T> Sized for [T] {}

enum Coin { case heads; case tails }
impl Sized for Coin { var count: Int { 2 } }

func summary<S: Sized>(_ items: S) -> String {
    if items.isEmpty { "nothing" } else { f"{items.count} items" }
}

func main() {
    assert(summary(Shelf(count: 0)) == "nothing")
    assert(summary(["a", "b"]) == "2 items")
    let erased: any Sized = Coin.heads
    assert(erased.count == 2)
}
```

The type can already have a property of that name. A stored field, a computed
property and a native one such as `count` of an array all work, and the `impl`
stays empty. It also replaces a default: an array answers `isEmpty` itself.
Otherwise write the property in the `impl`, as for `Coin`.

A trait can only read a property. A type may declare it with `let` or `var`.
Use a method where a caller changes something. In a trait
[with `any`](#dynamic-dispatch-with-any-trait), each read calls the getter of
the value inside.

**Reject** an `impl` without the property. `E0274` says to give `Crate` a
property `count`, or to write one in the block. A method `count()` does not
count as one:

```finch,compile_fail
trait Sized { var count: Int }

struct Crate {}
impl Crate { func count() -> Int { 3 } }
impl Sized for Crate {}

func main() {}
```

### One block for a trait and its supertraits

An `impl` block can hold the methods of the trait that it names and of every
trait that this one requires, at any depth:

```finch
trait Named { func name() -> String }
trait Priced: Named {
    func price() -> Int
    func line() -> String { f"{self.name()} {self.price()}" }
}
trait Sold: Priced { func seller() -> String }

struct Seed { let kind: String }
impl Sold for Seed {
    func name() -> String { self.kind }
    func price() -> Int { 3 }
    func seller() -> String { "wren" }
}

func label<T: Named>(_ item: T) -> String { item.name() }

func main() {
    let seed = Seed(kind: "millet")
    assert(seed.line() == "millet 3")
    assert(label(seed) == "millet")
}
```

This is short for three blocks. A type implements each trait once, so either
write the methods of `Named` here or in an `impl Named for Seed`, not in both.
The error `E0265` shows both places. The same rule holds for a trait that the
compiler implements, such as `Equatable` in the header of the type.

A large trait can therefore be divided into smaller ones, and the types that
implement it stay as they are.

**A supertrait with no method in the block is not implemented,** even if it
has only defaults. **Reject** the block below. `E0266` names `Rare`, and the
line to add is `impl Rare for Seed {}`:

```finch,compile_fail
trait Named { func name() -> String }
trait Rare { func isRare() -> Bool { false } }
trait Priced: Named & Rare { func price() -> Int }

struct Seed {}
impl Priced for Seed {
    func name() -> String { "millet" }
    func price() -> Int { 3 }
}
```

**The conditions of the block count for each trait in it.** With
`impl<T: Debug> Priced for Box<T>` a method `name()` inside gives `Named` to a
`Box<T>` only if `T: Debug`. Write `impl<T> Named for Box<T>` apart if every
box has a name.

**Reject** a method that none of the traits declares (`E0275`). If two of the
supertraits declare a method with one name and the same labels, write a block
for each of them.

### Two traits with one method name

If two traits of a value have a method with the same name and labels, a call
does not say which one it means. No import decides, because a new import must
not change a result. A method of the type itself comes first.

**Reject** the call to `mark()`. The error `E0278` names both traits and
points at both methods:

```finch,compile_fail
trait Drawn { func mark() -> String }
trait Graded { func mark() -> String }

struct Sketch {}
impl Drawn for Sketch { func mark() -> String { "cross" } }
impl Graded for Sketch { func mark() -> String { "A" } }

func main() { print(Sketch().mark()) }
```

Choose with a type that names only one of them, a bound or `any`:

```finch
# trait Drawn { func mark() -> String }
# trait Graded { func mark() -> String }
# struct Sketch {}
# impl Drawn for Sketch { func mark() -> String { "cross" } }
# impl Graded for Sketch { func mark() -> String { "A" } }
func grade<T: Graded>(_ work: T) -> String { work.mark() }

func main() {
    let drawing: any Drawn = Sketch()
    assert(drawing.mark() == "cross")
    assert(grade(Sketch()) == "A")
}
```

### A trait does not repeat a supertrait

**Reject** a trait that declares a method or property of one of its
supertraits again, at any depth. A type would have both, and nobody could call
the lower one. The error `E0281` points at both places:

```finch,compile_fail
trait Drawn { func mark() -> String }
trait Sketched: Drawn { func mark() -> String { "line" } }
```

Another name or other labels make it a method of its own. If the lower trait
wanted to give a default, write that body in the upper trait. A type that
wants another result replaces it in its `impl`.

Two traits that do not know each other may have the same method, and a third
one may require both. A type then writes a block for each, and a caller
chooses as above, with `<T: Drawn>` or `any Drawn`.

### Static trait methods

Traits can also declare `static func` methods that return `Self` — used by `Decode` (`static func decode<D: Decoder>(from decoder: D) -> Result<Self, DecodeError>`):

```finch
pub trait Parseable {
    static func parse(_ text: String) -> Self?
}

func parseAll<T: Parseable>(_ words: [String]) -> [T] {
    words.compactMap { word in T.parse(word) }
}
```

Inside a method, `Self.name(...)` calls a static method of the implementing
type. A default body can call the trait's other requirements this way:

```finch
trait Model {
    static func table() -> String
    static func describe() -> String { f"table {Self.table()}" }
}

struct Bird {}
impl Model for Bird {
    static func table() -> String { "birds" }
}

assert(Bird.describe() == "table birds")
```

**Reject** a method that the trait does not declare. An implementation might
not have it. Finch reports `E0358` at `count`.

```finch,compile_fail
trait Model {
    static func describe() -> String { f"{Self.count()} rows" }
}
```

A type and its traits can use one name for several functions if the labels
differ. The call says which one it means. This is the same for methods:

```finch
trait Model {
    static func order(named name: String) -> String { f"by {name}" }
}

struct Bird {}
impl Bird {
    static func order() -> String { "by column" }
}
impl Model for Bird {}

assert(Bird.order() == "by column")
assert(Bird.order(named: "weight") == "by weight")
```

**Reject** a call whose labels fit none of them. `E0236` lists the names that
exist, `order()` and `order(named:)`.

```finch,compile_fail
trait Model {
    static func order(named name: String) -> String { f"by {name}" }
}

struct Bird {}
impl Bird {
    static func order() -> String { "by column" }
}
impl Model for Bird {}

func main() { print(Bird.order(by: "weight")) }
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
        return f"equal: {a.debugDescription()}"
    }
    return f"different: {a.debugDescription()} vs {b.debugDescription()}"
}
```

The error for a type that does not fit names the trait that is missing.
**Reject** the call to `rating` below. `E0368` says that `Book` "does not
conform to `Rated`: it has no `Titled`, which `Rated` needs". Each further
step is a note:

```finch,compile_fail
trait Titled { func title() -> String }
trait Rated: Titled { func stars() -> Int }

func rating<T: Rated>(_ item: T) -> String { f"{item.title()} {item.stars()}" }

struct Book {}
func main() { print(rating(Book())) }
```

Generic `struct` and `enum` types work the same way:

```finch
pub struct Box<T: Equatable>: Equatable {
    pub let value: T
}
```

### Type arguments in an annotation

An annotation names every type argument, as in `Box<Int>` or
`TimeoutError<IOError>`. **Reject** a name that leaves them out. `E0367`
points to `TimeoutError` and shows the full form, `TimeoutError<E>`.

```finch,compile_fail
func main() {
    let count: Result<Int, TimeoutError> = .ok(1)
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

pub trait Sequence {
    associatedtype Iter: Cursor
    func iter() -> Self.Iter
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

impl Sequence for Scores {
    func iter() -> ScoreCursor {
        return ScoreCursor(values: self.values, index: 0)
    }
}
```

Finch infers `ScoreCursor.Item` as `Int` and `Scores.Iter` as `ScoreCursor`.
Every `Cursor` is a `Sequence`, and every `Sequence` is an `Iterable`.
A collection opens a new position on each call to `iter()`. Calling
`iter()` on a cursor returns that same position. A source that needs a
scope to start producer tasks can implement `Iterable` directly.

Keep direct bounds inline (`<C: Iterable>`) and use `where` for associated
type equalities and bounds. For an iterable, `C.Item` means
`C.Iter.Item`. When another bound also supplies an `Item` type, spell
the loop element `C.Iter.Item` to avoid ambiguity.

```finch
func sumIterable<C: Iterable>(_ items: C) -> Int where C.Item == Int {
    var total = 0
    for item in items {
        total += item
    }
    return total
}
```

### The associated types of a supertrait

A trait that requires another one can use its associated types, in a method
that it requires and in one that it provides. Here `Self.Item` is the item of
the `Sequence`. `[T]` takes the slow `has`, and `Span` brings a faster one:

```finch
trait Bag: Sequence {
    func adding(_ item: Self.Item) -> Self
    func has(_ item: Self.Item) -> Bool where Self.Item: Equatable {
        for other in self { if other == item { return true } }
        return false
    }
}

impl<T> Bag for [T] {
    func adding(_ item: T) -> [T] { self.appending(item) }
}

class Steps { let end: Int
    var next: Int }
impl Cursor for Steps {
    func next() -> Int? {
        if self.next == self.end { return nil }
        self.next += 1
        return .some(self.next - 1)
    }
}

struct Span { let end: Int }
impl Sequence for Span { func iter() -> Steps { Steps(end: self.end, next: 0) } }
impl Bag for Span {
    func adding(_ item: Int) -> Span { Span(end: item + 1) }
    func has(_ item: Self.Item) -> Bool { item >= 0 && item < self.end }
}

func main() {
    assert(["owl"].adding("wren").has("wren"))
    assert(Span(end: 3).adding(9).has(8))
}
```

In an `impl` write the type itself, as in `adding`, or `Self.Item`, as in
`has`. Both mean the same. At least one method must state the type.

**Reject** another type. `Few` holds `Int`, so the error `E0272` marks `item`
and says that the trait expects `Int`:

```finch,compile_fail
trait Source { associatedtype Item
    func first() -> Self.Item }
trait Search: Source { func has(_ item: Self.Item) -> Bool }

struct Few { let items: [Int] }
impl Source for Few { func first() -> Int { self.items[0] } }
impl Search for Few { func has(_ item: String) -> Bool { false } }
```

### Conditions on an implementing method

A caller that knows only the trait checks the conditions that the trait
states. An implementing method may ask for the same or for less, and never
for more. Here `ByValue` needs only `Equatable`, although the trait
promises `Hashable`:

```finch
trait Source { associatedtype Item
    func next() -> Self.Item }
trait Checker { func same<S: Source>(_ a: S, _ b: S) -> Bool where S.Item: Hashable }

struct ByValue {}
impl Checker for ByValue {
    func same<S: Source>(_ a: S, _ b: S) -> Bool where S.Item: Equatable { a.next() == b.next() }
}

struct Ring: Debug { let number: Int }
impl Source for Ring { func next() -> Int { self.number } }

func main() {
    assert(ByValue().same(Ring(number: 7), Ring(number: 7)))
}
```

**Reject** `where S.Item: Send` below. Finch marks the method with `E0271`.
Otherwise a caller could pass a value that must stay on one task, and the
method would share it.

```finch,compile_fail
trait Source { associatedtype Item
    func next() -> Self.Item }
trait Worker { func run<S: Source>(_ source: S) }

struct Parallel {}
impl Worker for Parallel {
    func run<S: Source>(_ source: S) where S.Item: Send {}
}
```

Add the condition to the method in the trait, or remove it from the
implementation.

### Conditions on a type

A struct, class, actor or enum can have a `where` clause too. It holds for
every use of the type, like an inline bound. So each `Shelf` below has a
source of items with a name, and its methods can rely on that:

```finch
trait Named { func name() -> String }
trait Source { associatedtype Item
    func first() -> Self.Item }

struct Bird: Debug { let kind: String }
impl Named for Bird { func name() -> String { self.kind } }
struct Aviary {}
impl Source for Aviary { func first() -> Bird { Bird(kind: "wren") } }

struct Shelf<S: Source> where S.Item: Named { let source: S }
impl<S: Source> Shelf<S> where S.Item: Named {
    func label() -> String { self.source.first().name() }
}

func label<S: Source>(_ shelf: Shelf<S>) -> String where S.Item: Named { shelf.label() }

func main() {
    assert(label(Shelf(source: Aviary())) == "wren")
}
```

An `impl`, a function or another type that passes its own parameter on
repeats the condition, as `label` does here. An alias cannot have one. Each
use of the alias is checked instead.

**Reject** a type argument that does not meet the condition. The error `E0368`
is the one of an inline bound:

```finch,compile_fail
trait Named { func name() -> String }
trait Source { associatedtype Item
    func first() -> Self.Item }

struct Numbers {}
impl Source for Numbers { func first() -> Int { 1 } }
struct Shelf<S: Source> where S.Item: Named { let source: S }

func main() {
    let shelf = Shelf(source: Numbers())
}
```

A bound on the parameter itself stands inline here too. **Reject**
`struct Tag<T> where T: Named`, with `E0242`, and write `struct Tag<T: Named>`.

### Conditional implementations

An `impl` can require a particular associated type. Here only sources
that return an `Int` support `adjusted(by:)`. The method body can add
an integer because the `where` clause guarantees the type of `fetch()`.

```finch
trait Source {
    associatedtype Value
    func fetch() -> Self.Value
}

struct Reading<T> { let value: T }
impl<T> Source for Reading<T> {
    func fetch() -> T { self.value }
}

struct Packet<T> { let source: T }
impl<T: Source> Packet<T> where T.Value == Int {
    func adjusted(by n: Int) -> Int { self.source.fetch() + n }
}

func main() {
    let packet = Packet(source: Reading(value: 40))
    let adjust = packet.adjusted(by:)
    precondition(adjust(2) == 42)
}
```

Finch checks the complete receiver type when you call a method, save a
method in a variable, or use a static method. For example, an
`impl<T> Pair<T, T>` requires both elements to have the same type.

**Reject** the method reference below. The source produces a `String`,
so the packet does not satisfy the `Int` requirement.

```finch,compile_fail
# trait Source {
#     associatedtype Value
#     func fetch() -> Self.Value
# }
# struct Reading<T> { let value: T }
# impl<T> Source for Reading<T> { func fetch() -> T { self.value } }
# struct Packet<T> { let source: T }
# impl<T: Source> Packet<T> where T.Value == Int {
#     func adjusted(by n: Int) -> Int { self.source.fetch() + n }
# }
func main() {
    let packet = Packet(source: Reading(value: "forty"))
    let adjust = packet.adjusted(by:)
    print(adjust(2))
}
```

An `impl` can also cover every type with a bound, and `any` values with it:

```finch
trait Named { func name() -> String }
trait Greeter { func greet() -> String }
impl<T: Named> Greeter for T { func greet() -> String { f"Hello {self.name()}" } }

struct Guest {}
impl Named for Guest { func name() -> String { "Ada" } }

func main() {
    let guest: any Named = Guest()
    assert(guest.greet() == "Hello Ada")
}
```

**Reject** two of them that need each other. No type could have either trait,
so `E0376` names both:

```finch,compile_fail
trait Named { func name() -> String }
trait Titled { func title() -> String }
impl<T: Titled> Named for T { func name() -> String { self.title() } }
impl<T: Named> Titled for T { func title() -> String { self.name() } }
```

A condition belongs to an `impl` or to a method. **Reject** one after the
name of a trait (`E0130`):

```finch,compile_fail
trait Source { associatedtype Item
    func next() -> Self.Item }
trait Search: Source where Self.Item: Equatable { func has(_ item: Self.Item) -> Bool }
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

`Map<K, V>` is another name for `Dictionary<K, V>` in the same way.

**Reject** a declaration with the name of a built-in type. These names always
mean the built-in type, so nothing could use yours. The
names are `Bool`, `String`, `Float64`, `Int`, `UInt` and the sized integers,
`Array`, `Dictionary`, `Map`, `Set`, `Optional`, `Result`, `Void` and `Never`.
Finch reports `E0209` at the name, for a struct, class, actor, enum, trait,
alias or free function, for a generic parameter such as `<Set>`, and for an
import such as `import shop.Set`:

```finch,compile_fail
import collections

typealias Map<K: Hashable, V> = collections.OrderedDict<K, V>
```

Choose another name, such as `Table`. The other names of the standard library
are free. A module can declare its own `Range` or `Stream`.

Aliases can refer to later declarations in the module. Every alias
must expand to a complete type. For example, both names below expand
to `Result<Int, String>`.

```finch
typealias Count = Reply<Int>
typealias Reply<T> = Result<T, String>

func main() {
    let n: Count = .ok(42)
    precondition(n.ok() == .some(42))
}
```

**Reject** `Reply<>` in a type annotation. `Reply` still needs one
type argument. **Reject** the reference to `Path` inside `Step` below
because it sends alias expansion back to `Path`.

```finch,compile_fail
typealias Path = [Step]
typealias Step = Path?
```

### Fixing one type argument

Suppose the first decision always grants or denies permission. The
second decision might be a seat number or a route. Give the pair a
shorter name that leaves just the second type open.

```finch
enum FirstDecisionType {
    case allow
    case deny
}

struct TwoDecisions<A, B> {
    let first: A
    let second: B
}

typealias OneDecision<T> = TwoDecisions<FirstDecisionType, T>

func selected<T>(_ pair: OneDecision<T>) -> T {
    pair.second
}

func main() {
    let seat = OneDecision<Int>(first: .allow, second: 7)
    let full: TwoDecisions<FirstDecisionType, Int> = seat
    precondition(selected(full) == 7)

    let route = TwoDecisions(first: FirstDecisionType.allow, second: "Paris")
    let short: OneDecision<String> = route
    precondition(selected(short) == "Paris")
}
```

`OneDecision<Int>` and `TwoDecisions<FirstDecisionType, Int>` are the
same type. Assignment works in both directions without a conversion.
The alias fixes a **type**. Each value still supplies both decisions,
so the first field can hold either `.allow` or `.deny`.

When constructing through the alias, write `OneDecision<Int>(…)`.
Finch currently requires the alias argument there. The original
`TwoDecisions(…)` constructor can infer both types from its arguments.

**Reject** `OneDecision<Int>(first: 1, second: 7)`. Only the second
field takes an `Int`. The first still requires `FirstDecisionType`.

## Recursion in generic code

Finch compiles a concrete version of a generic function for each set
of type arguments. A recursive call can reuse the same version. Here
`times` changes with every call and `T` stays `String` throughout.

```finch
func repeatValue<T>(_ value: T, times: Int) -> [T] {
    if times <= 0 { return [] }
    return repeatValue(value, times: times - 1).appending(value)
}

func main() {
    precondition(repeatValue("finch", times: 2) == ["finch", "finch"])
}
```

**Reject** the call to `nest([value], ...)` below. The compiler would
need `nest<Int>`, `nest<[Int]>`, `nest<[[Int]]>` and so on. The test
on `times` runs after compilation and cannot bound the number of
versions the compiler must prepare.

```finch,compile_fail
func nest<T>(_ value: T, times: Int) {
    if times > 0 { nest([value], times: times - 1) }
}

func main() { nest(42, times: 2) }
```

The same rule permits `Node<T>` to hold a reference to another
`Node<T>`. A field of type `Node<[T]>?` would require an unbounded
family of layouts. Finch reports `E0378` at a call or field that
grows its own type arguments.

A finite type can also get too large. Replacing `value` with
`(value, value)` at each step doubles the number of copies of its type.
Finch limits one expanded type to 128 levels and 4,096 components.
If you see `E0377`, use a named struct for repeated fields or an array
for a variable number of values. The limit counts the element type of
an array once, regardless of how many elements the array holds.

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

A function can also return an existential. Finch keeps the value together
with the methods that implement its traits. This works for an implicit
return, an explicit `return`, and a value stored in a field.

Combine bounds with `&`. Here the caller can ask for both a score and a
name. Passing the medal to `score` keeps the same implementation of
`points()` even though the parameter exposes only `Scored`.

```finch
trait Named { func name() -> String }
trait Scored { func points() -> Int }

struct Medal { let title: String; let value: Int }
impl Named for Medal { func name() -> String { self.title } }
impl Scored for Medal { func points() -> Int { self.value } }

func winner() -> any Named & Scored {
    Medal(title: "Gold", value: 50)
}

func score(_ award: any Scored) -> Int { award.points() }

func main() {
    let medal = winner()
    precondition(medal.name() == "Gold")
    precondition(score(medal) == 50)
}
```

**Reject** `func winner() -> any Named & Scored { "Gold" }`. A string
doesn't implement both traits.

A value that several tasks use has to be `Send`. Say it once, where you
declare the trait. Then each `any Clock` is `Send`, also in a field or a
closure, and also if a supertrait asks for it:

```finch
trait Clock: Send { func now() -> Int }

struct Fixed { let at: Int }
impl Clock for Fixed { func now() -> Int { self.at } }

struct Schedule { let clock: any Clock }

func main() {
    let schedule = Schedule(clock: Fixed(at: 3))
    par let first = schedule.clock.now()
    par let second = schedule.clock.now()
    assert(first + second == 6)
}
```

If the trait does not need `Send`, write `any Scored & Send` where the value
crosses tasks. Finch checks the guarantee before it hides the concrete type.
**Reject** the conversion below. `E0370` names the field that stays on one
task:

```finch,compile_fail
trait Scored { func points() -> Int }

class Tally { var total: Int }
impl Scored for Tally { func points() -> Int { self.total } }

func share(_ tally: Tally) -> any Scored & Send { tally }
func main() {}
```

## Closures passed to a trait method

A call through `any Trait` or a generic bound can reach any implementation,
including one written later in another module. The caller sees only the
requirement. A closure parameter of a trait method therefore stays on the
calling task, and so does a struct that holds a plain closure. The method
can still call it many times or wrap it in `tasks.withTimeout`.

Add `& Send` in the requirement when an implementation may run the closure
on several tasks:

```finch
trait Runner {
    func total(_ job: ((Int) -> Int) & Send) -> Int
}

struct Parallel { let extra: Int }
impl Runner for Parallel {
    func total(_ job: ((Int) -> Int) & Send) -> Int {
        par let a = job(1)
        par let b = job(2)
        return a + b + self.extra
    }
}

func scaled(_ runner: any Runner, by n: Int) -> Int {
    runner.total { value in value * n }
}

func main() { precondition(scaled(Parallel(extra: 1), by: 10) == 31) }
```

Every caller then supplies a [sendable closure](functions-and-closures.md#storing-a-closure-that-several-tasks-call).
Finch checks its captures where it is written.

**Reject** an implementation that shares a plain closure. Its callers were
never told that `job` might run twice at once, and one of them could change
a captured variable. Finch reports `E0421` at the use of `job` and suggests
the type to declare.

```finch,compile_fail
trait Runner {
    func total(_ job: (Int) -> Int) -> Int
}

struct Parallel { let extra: Int }
impl Runner for Parallel {
    func total(_ job: (Int) -> Int) -> Int {
        par let a = job(1)
        par let b = job(2)
        return a + b + self.extra
    }
}
```

A default body follows the same rule. For a generic parameter, write
`func run<J: Job & Send>(_ job: J)`.

A trait method also cannot receive a function that shares its own argument.
See [functions that share an argument](functions-and-closures.md#functions-that-share-an-argument).

## Arithmetic operators

`+`, `-`, `*`, `/` and `%` work on the numbers of the language and, through
standard traits, on a struct that is a number. `a + b` calls
`a.adding(b)`, as `a < b` calls `a.compare(to: b)`. You implement a trait.
There is no way to write a function called `+`.

Each sign has one trait, because a type can have one without the other. A
tally adds and never subtracts. A price divides and has no remainder.

| Sign | Trait | Method | Also gives |
| --- | --- | --- | --- |
| `a + b` | `Addable` | `adding(_:)` | `+=` |
| `a - b` | `Additive: Addable` | `subtracting(_:)` | `-=` |
| `-a` | `Signed: Additive` | `negated()` | |
| `a * b` | `Multiplicative` | `multiplied(by:)` | `*=` |
| `a / b` | `Divisible` | `divided(by:)` | `/=` |
| `a % b` | `Remainder` | `remainder(dividingBy:)` | `%=` |
| | `Zero: Addable` | `static func zero()` | `sum()` of an array |

One `impl` block may hold the methods of a trait and of those it is built
on. Below, `Signed` brings `+`, `-` and the sign:

```finch
struct Meters: Equatable, Debug {
    let value: Int
}

impl Signed for Meters {
    func adding(_ other: Meters) -> Meters { Meters(value: self.value + other.value) }
    func subtracting(_ other: Meters) -> Meters { Meters(value: self.value - other.value) }
    func negated() -> Meters { Meters(value: -self.value) }
}

impl Zero for Meters {
    static func zero() -> Meters { Meters(value: 0) }
}

func middle<T: Addable & Divisible>(_ a: T, _ b: T, two: T) -> T { (a + b) / two }

func main() {
    let walk = Meters(value: 300)
    let climb = Meters(value: 40)
    print(f"{walk + climb!r} {walk - climb!r} {-climb!r}")           // Meters(value: 340) Meters(value: 260) Meters(value: -40)
    print(f"{[walk, climb].sum()!r} {[1, 2, 3].sum()} {[0.5, 0.25].sum()}")   // Meters(value: 340) 6 0.75
    print(f"{middle(1.0, 2.0, two: 2.0)} {middle(7, 8, two: 2)}")   // 1.5 7
}
```

`Meters` is not `Multiplicative`: metres times metres are not metres. A
generic function asks for the signs it uses and no more. `middle` takes a
`Float64` and an `Int`. With `Remainder` in its bounds it would refuse
the `Float64`.

`Int`, its sized relatives and `Float64` implement the traits of the signs
they have. An unsigned integer is not `Signed`, and `Float64` has no `%`. A
`String` and an array are `Addable`, so generic code can join them. They
are not `Zero`. Use `join` for the texts of an array.

`sum()` starts from `zero()`. An amount of money has no zero without a
currency, so `money.Money` has `+` and no `sum()`: use `reduce`. If several
functions want the same signs, name them once with a trait:

```finch
trait Field: Zero & Signed & Multiplicative & Divisible {}
impl Field for Float64 {}

func scaled<T: Field>(_ values: [T], to size: T) -> [T] {
    let total = values.sum()
    return values.map { value in value * size / total }
}

func main() { print(f"{scaled([1.0, 3.0], to: 100.0)!r}") }   // [25, 75]
```

The rules are few and the compiler checks each one:

- **Both sides and the result have one type.** The left side selects the
  method. Use a named method for another type, such as `scaled(by: 3)`.
- **Only a struct** can implement these traits. Its receiver cannot change,
  so `a + b` leaves `a` and `b` as they were.
- **`a += b` is `a = a + b`.** It cannot be defined apart.
- **The methods do not wait.** They cannot suspend, block a worker or start
  a task, in anything they call. They may allocate, and they may stop the
  program as `+` of `Int` does for an overflow. A call through a stored
  closure is not followed.
- **The package of the type writes the `impl`,** by the [coherence
  rule](#coherence-one-field-wrappers-and-typealias) for every standard trait.
- No other operator can be given to a type: not `<<`, `&`, `|` or a call.
  [Brackets](#brackets-and-literals) have traits of their own.

**Reject** a sign that the bounds do not name. The error `E0356` is at the
operator and says what to add:

```finch,compile_fail
func area<T: Multiplicative>(_ side: T) -> T { side * side + side } // add `Addable` to the bounds of `T`
```

**Reject** a sum without a zero. The error `E0371` is at the call:

```finch,compile_fail
func main() { print(["a", "b"].sum()) } // sum() requires elements conforming to `Zero`
```

**Reject** two types. The error `E0356` is at the operator:

```finch,compile_fail
struct Meters { let value: Int }
impl Additive for Meters {
    func adding(_ other: Meters) -> Meters { Meters(value: self.value + other.value) }
    func subtracting(_ other: Meters) -> Meters { Meters(value: self.value - other.value) }
}
func longer(_ walk: Meters) -> Meters { walk + 30 }
```

**Reject** a class. The error `E0280` is at the `impl`. With `a += b` the
variable would name a new object, and every other holder of the old one
would see no change:

```finch,compile_fail
class Counter { var count: Int }
impl Additive for Counter {
    func adding(_ other: Counter) -> Counter { Counter(count: self.count + other.count) }
    func subtracting(_ other: Counter) -> Counter { Counter(count: self.count - other.count) }
}
```

**Reject** a method that waits. The error `E0446` is at the method and
names the path to the wait:

```finch,compile_fail
import tasks
import time

struct Report { let lines: Int }
impl Additive for Report {
    func adding(_ other: Report) -> Report {
        tasks.sleep(time.Duration.milliseconds(5))
        return Report(lines: self.lines + other.lines)
    }
    func subtracting(_ other: Report) -> Report { Report(lines: self.lines - other.lines) }
}
```

The compiler cannot know that `adding` adds. `finch lint` reports the
plainest cases as
[`operator-not-arithmetic`](testing-formatting-and-editors.md#lint-catalog): a
method that never reads its other side, that always stops the program, or
that joins a collection or a text of both sides in a type with more signs
than `+`. Give such an operation a name.

## Brackets and literals

A type of your own can stand where a dictionary, a set or an array stands
now, and only the type changes. `x[key]`, `x[index]`, an assignment to them
and a literal each call one method of a trait from the module `collections`:

| You write | Trait | Method |
| --- | --- | --- |
| `x[key]`, an optional | `Lookup` | `get(_:)` |
| `x[key] = v` | `Keyed: Lookup` | `updating(_:_:)` |
| `x[index]` | `Indexed: Container` | `item(at:)` |
| `x[index] = v` | `Indexed: Container` | `updating(at:_:)` |
| `[a, b]` | `ListLiteral` | `static func from(items:)` |
| `[a: b]` | `KeyedLiteral` | `static func from(entries:)` |
| `#{a, b}` | `SetLiteral` | `static func from(members:)` |

The rest comes with the trait. `Lookup` also gives `containsKey(_:)` and
`get(_:default:)`, `Keyed` gives `inserting(_:forKey:)` and `merging`, and
`Indexed` gives `replacing(at:with:)`, `get(_:)`, `first` and `last`.

This dictionary keeps the order of its keys and has a value for keys that
are missing:

```finch
import collections

struct OrderedDefaults<K: Hashable, V> {
    let fallback: V? = nil
    let order: [K] = []
    let map: [K: V] = [:]
}

impl<K: Hashable, V> Keyed for OrderedDefaults<K, V> {
    func get(_ key: K) -> V? {
        if let found = self.map[key] { .some(found) } else { self.fallback }
    }
    func updating(_ key: K, _ change: (V?) -> V) -> OrderedDefaults<K, V> {
        let order = if self.map.containsKey(key) { self.order } else { self.order.appending(key) }
        let fallback = self.fallback
        var map = self.map
        map[key] = change(if let old = map[key] { .some(old) } else { fallback })
        return self.copy(order: order, map: map)
    }
    func removing(_ key: K) -> OrderedDefaults<K, V> {
        self.copy(order: self.order.filter { k in k != key }, map: self.map.removing(key))
    }
}

impl<K: Hashable, V> KeyedLiteral for OrderedDefaults<K, V> {
    static func from(entries: [(K, V)]) -> OrderedDefaults<K, V> {
        var all = OrderedDefaults<K, V>()
        for (key, value) in entries { all[key] = value }
        return all
    }
}

func main() {
    var rooms: OrderedDefaults<String, [Int]> = ["hall": [1]]
    rooms["attic"] = [5]
    rooms["hall"] = (rooms["hall"] ?? []) + [2]
    print(f"{rooms["hall"]!r} {rooms.order!r}")   // some([1, 2]) ["hall", "attic"]
}
```

`x[key] = v` stands for `x = x.updating(key) { _ in v }`. If the right side
reads the entry, `updating` hands the old value to it, so
`rooms["hall"] = (rooms["hall"] ?? []) + [2]` does not copy the list. Two
rules for `updating` keep it that way:

- Call `change` once, on the entry in the collection that holds it, as in
  `map[key] = change(map[key])`. A copy of the old value elsewhere is a second
  owner, and [the list is copied](strings-and-collections.md#what-still-copies).
- Pass `change` what `get` returns for the key, also for a missing one.
  Whether the compiler reads the entry with `get` or gets it from `updating`
  depends on the right side of the assignment.

The program sees the order of a native collection. The key is evaluated
first and once, then the right side from left to right. If something can
leave the statement after the read, as in `x[k] = check(x[k])?`, the old
value has to survive, so it is read with `get` and copied if it changes.
Brackets nest: in `grid[1][0] += 1` the inner update is the change of the outer
one. `x.get(k)` and `x.get(k, default: d)` count as reads of the entry too.

A literal acts like the call of its trait. `[a, b]` for a type `T` does what
`T.from(items: [a, b])` does, `[a: b]` what `T.from(entries: [(a, b)])` does and
`#{a, b}` what `T.from(members: [a, b])` does. The parts are evaluated from left to
right, each key before its value, and then the value is made. If a `?` leaves
the statement in between, nothing is made. Arrays, dictionaries and sets have
these traits too. The compiler makes them without the call, which only saves
time:

```finch
import collections

func main() {
    let seats = ["Ada": 1, "Lin": 2, "Ada": 3]
    assert(seats == Dictionary<String, Int>.from(entries: [("Ada", 1), ("Lin", 2), ("Ada", 3)]))
    assert(seats["Ada"] == .some(3))   // the last value counts
}
```

A literal takes a library type only where the program writes one: for a
variable, a parameter, a field or a result. `let list = [1, 2]` is an array and
`let set = #{1, 2}` a `Set`. A type can have `ListLiteral` and `SetLiteral`, as `Set`
and `OrderedSet` do:

```finch
import collections

struct Badges { let names: [String] }

impl SetLiteral for Badges {
    static func from(members: [String]) -> Badges { Badges(names: Set.from(members).toArray().sorted()) }
}

func main() {
    let badges: Badges = #{"swim", "climb", "swim"}
    let order: collections.OrderedSet<String> = #{"swim", "climb", "swim"}
    print(f"{badges.names!r} {order.toArray()!r}")   // ["climb", "swim"] ["swim", "climb"]
}
```

Nothing is converted, so a variable that holds an array does not become your
type. The error names the function that makes one. For a parameter that takes any sequence with known items, such as
`merging(_:)`, a literal is an array or a dictionary with those items. So
`rooms.merging(["attic": []])` needs no annotation.

An empty literal can also be a default or a module constant. There `[]`,
`[:]` and `#{}` are the value `T()`, and `from` does not run:

```finch
import collections

struct Room {
    let seats: collections.OrderedDict<String, Int> = [:]
    let waiting: collections.Deque<String> = []
}

let NOBODY: collections.Deque<String> = []

func main() {
    precondition(Room().seats.isEmpty && Room().waiting == NOBODY)
}
```

This holds for fields, values of enum cases, parameters and constants, if the
type is a struct without its own `init` and each of its fields has a default.
Everywhere else `[]` calls `from(items: [])`. So let `from` return `T()` for no
items. If yours returns something else, `T()` counts in a default and `from`
counts in the code of a function or closure.

**Reject** a literal with items as [a constant](actors-locks-and-cleanup.md#what-a-constant-can-hold),
because `from` would have to run. Finch reports `E0301` for a default and
`E0405` for a module constant. The default of a class or actor field runs for
each object, so it can have items.

```finch,compile_fail
import collections

struct Room { let waiting: collections.Deque<String> = ["Ada"] }
```

The rules that the compiler checks:

- **Brackets have one meaning.** A type has `Lookup` or `Indexed`, never both
  (`E0282`).
- **An assignment needs a value type.** A class can have `Lookup`. It cannot
  have `Keyed` or `Indexed` (`E0280`), because `x[k] = v` gives `x` another
  value, and others that hold the object would not see it.
- **`x[key]` is optional,** so `x[key] += 1` needs a default, as for a
  dictionary (`E0331`). `x[index] += 1` works.
- **Only the traits of `collections` count,** not others with the same name.

**Reject** brackets on a type without the trait. The error `E0342` is at the
subscript and names the traits:

```finch,compile_fail
struct Shelf { let books: [String] }
func main() { print(Shelf(books: ["Emma"])[0]) } // `Shelf` does not support subscript indexing
```

**Reject** an assignment to a type that is only read. The error `E0342` is at
the subscript:

```finch,compile_fail
import collections

struct Codes { let map: [String: Int] = ["fi": 358] }
impl Lookup for Codes { func get(_ key: String) -> Int? { self.map[key] } }
func main() {
    var codes = Codes()
    codes["se"] = 46 // `Keyed` adds `updating(_:_:)` and `removing(_:)`
    print(codes["se"] ?? 0)
}
```

**Reject** a literal with a wrong item. The error `E0371` is at the item:

```finch,compile_fail
import collections

struct Trail { let stops: [String] }
impl ListLiteral for Trail { static func from(items: [String]) -> Trail { Trail(stops: items) } }
func main() {
    let trail: Trail = ["lake", 3] // expected `String`, found `Int`
    print(trail.stops.count)
}
```

**Reject** a variable that holds an array. The error `E0371` is at the
variable, and `finch lint --fix` writes the call:

```finch,compile_fail
import collections

func main() {
    let stops = ["lake", "hut"]
    let trail: collections.Deque<String> = stops // write `Deque<String>.from(items: ...)`
    print(trail.count)
}
```

**Reject** a literal for a type without the trait. The error `E0371` is at the
literal and says what the type needs instead:

```finch,compile_fail
import collections

func main() {
    let sizes: collections.DefaultDict<String, Int> = [:] // write `DefaultDict(fallback: ...)`
    print(sizes.count)
}
```

## Compiler-synthesized conformances

You can request automatic compiler synthesis for standard traits directly in the header of a `struct` or `enum`:

```finch
pub struct Point: Equatable, Hashable, Debug {
    pub let x: Int
    pub let y: Int
}
```

Supported synthesized traits include `Equatable`, `Hashable`, `Debug`, `Encode`, and `Decode` (see [JSON codecs](json-and-rust-interop.md) for codec synthesis).

Key synthesis rules:

- **Includes all stored fields** (public and private).
- **Custom implementation?** Simply omit that trait from the type header and write an explicit `impl Trait for Type` block instead. Empty `impl` blocks never trigger synthesis.
- **Core standard library traits** you will implement or derive frequently:
  - `Equatable` (`equals(_:) -> Bool`, powers `==` and `!=`)
  - `Hashable: Equatable` (`hash(into: Hasher)`)
  - `Comparable: Equatable` (`compare(to:) -> Ordering`, powers `<`, `<=`, `>`, `>=`, `sorted()`, `min()` and `max()`)
  - `Addable`, `Additive`, `Signed`, `Multiplicative`, `Divisible`, `Remainder` and `Zero` (power `+`, `-`, `*`, `/`, `%` and `sum()`, see [arithmetic operators](#arithmetic-operators))
  - `Display` (`description() -> String`)
  - `Debug` (`debugDescription() -> String`)
  - [`strings.FromText`](stdlib/strings.md#reading-any-type-from-text) (`static func parse(_:) -> Result<Self, Failure>`)

See [Prelude & Core Traits](stdlib/prelude.md) for the complete signatures of every standard library trait and trait utility.

Next, learn how to organize larger Finch programs across directories, packages, and multi-crate workspaces in [Modules, Packages, and Workspaces](modules-and-workspaces.md).
