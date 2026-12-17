# Traits and packages

A trait describes behavior. A type can acquire that behavior separately
from its declaration. Start with methods and explicit conformance. A class
provides identity and cannot inherit from another class. Use `impl Type`
for ordinary methods and `impl Trait for Type` for a handwritten
conformance. To request [compiler synthesis](reflection.md#requesting-synthesis-without-an-attribute),
list the supported traits on the type, as in `struct Point: Encode, Debug`.
The compiler supplies the corresponding implementations.

```finch
trait Scored {
    func points() -> Int

    func label() -> String {
        "\(self.points()) points"
    }
}

struct Bonus {
    let amount: Int
}

impl Scored for Bonus {
    func points() -> Int {
        return self.amount
    }
}

func twice<T: Scored>(_ item: T) -> Int {
    return item.points() + item.points()
}

func pointsOf(_ item: any Scored) -> Int {
    return item.points()
}
```

`twice(Bonus(amount: 21))` returns 42. Check the generic body against its
bounds when it is defined. **Reject** a reference to `item.amount` in
`twice` even if every current caller passes a `Bonus`. A new implementation
may compute its score without storing a field.

The standard [`Drop` trait](resources.md#user-defined-cleanup) has a
special invocation rule. Only the runtime can invoke its hook, even
through a generic bound or an erased receiver. Recognize the standard
trait by declaration identity. A library method named `drop` on an
unrelated type remains an ordinary method.

## Default trait methods

**Decision.** A method with a body in a trait supplies a default.
Every explicit conformance must implement the methods without bodies.
It can replace a default by defining the matching method in
`impl Trait for Type`. No extra keyword is needed.

`Bonus` implements only `points()`. Its default `label()` calls that
implementation through `self`. A second type can customize the label.

```finch
struct Medal {
    let name: String
    let value: Int
}

impl Scored for Medal {
    func points() -> Int { self.value }
    func label() -> String { self.name }
}

func caption<T: Scored>(_ item: T) -> String {
    item.label()
}

let bonus = Bonus(amount: 21)
let medal = Medal(name: "Gold", value: 50)
let first = caption(bonus)
let second = caption(medal)
```

Expect `"21 points"` and `"Gold"`. Direct calls and calls through
`any Scored` must agree with `caption`. Calls from one default to
another method on `self` use the same conformance, including any
replacement. A type still declares its conformance explicitly even
when every method has a default.

Check the default once using the trait's declared requirements and
the method's bounds. **Reject** `self.amount` in the default. Only
`Bonus` supplies that field. **Reject** a conformance missing
`points()` and a replacement `label() -> Int`. A replacement must
preserve the external labels, parameter and result types, generic
requirements and isolation guarantees. It cannot demand stronger
bounds from callers.

Only the matching trait implementation replaces a default. A method
in `impl Medal` cannot silently change what `caption` calls. If two
visible traits offer the same name and labels, keep their methods
distinct and diagnose an ambiguous call. A generic helper bounded by
one trait can select that trait's method. Never choose by import order.

The [database example](sync.md#one-query-across-three-receivers) uses a
generic default to share row handling across a database, a checked-out
connection and a transaction.

## Static trait methods

**Decision.** A trait can require a `static func`. Call it on a
concrete type or a named type parameter with the required bound.
A static method can name `Self` but has no instance `self`.

```finch
func readValue<T: Decode, D: Decoder>(from reader: D)
    -> Result<T, DecodeError> {
    T.decode(from: reader)
}
```

Given a reader for the integer 443 and an expected result of
`Result<Port, DecodeError>`, the call selects the [handwritten
decoder](decoding.md#validating-a-port) and runs `Port.parse(443)`
once. A generated decoder satisfies the same requirement.

**Reject** an implementation missing `static`, even when its name,
labels and result match. **Reject** constructing a value through
`any Decode`. An erased receiver supplies no concrete result type
for this call.

## Supertraits and bounded generic synthesis

**Decision.** Implemented on macOS arm64. A trait can require one or more
supertraits, as in the [core prelude traits](prelude.md#core-prelude-traits-and-types)
`trait Hashable: Equatable` and `trait Comparable: Equatable`. Any
conformance to the subtrait must also conform to every supertrait.

Compiler synthesis (`: Encode`, `: Decode`, `: Debug`, `: Equatable`,
`: Hashable`) also supports generic structs and enums when their generic
parameters carry the required trait bounds directly on the declaration:

```finch
struct Pair<T: Equatable>: Equatable {
    let first: T
    let second: T
}

enum Either<L: Debug, R: Debug>: Debug {
    case left(L)
    case right(R)
}

func check(_ a: Pair<Int>, _ b: Pair<Int>, _ e: Either<Int, String>) -> Bool {
    print(e.debugDescription())
    return a == b
}
```

Expect `check(Pair(first: 1, second: 2), Pair(first: 1, second: 2), Either<Int, String>.left(7))`
to print `Either.left(7)` and return `true`. Synthesis validates every
stored field and enum payload against the declaration's generic bounds.

**Reject** `struct Unbounded<T>: Equatable { let value: T }` because `T`
does not declare the `Equatable` bound required to synthesize equality for
stored field `value`. Also **reject** implementing `Comparable` for a type
that lacks `Equatable` (missing supertrait `Equatable`).

## Where the concrete type lives

| Form | What the compiler knows |
| --- | --- |
| `T: Scored` | Every occurrence of `T` in one instantiation denotes the same type. |
| `any Scored` | Each value carries a concrete implementation chosen at runtime. |

Always name a generic type parameter. Use two named parameters when
the concrete types may differ. Use one repeated name to require identical
types. There is no shorthand for an unnamed generic parameter. Dynamic
erasure with `any` serves a different purpose.

First specialize generics for concrete types. Later allow a heterogeneous
`[any Scored]`. An erased value needs operations to copy, destroy, and call
methods on its payload. Start with a box and a witness table. Test an inline
payload only if allocation shows up in profiles. The
[method rule](construction.md) keeps struct receivers read-only.
A trait method that returns a replacement `Self` needs a concrete type
at the call site.

Only methods whose argument and result types are known after erasure may
be called through `any`. For example, a method taking a second `Self`
cannot safely accept an arbitrary `any Scored`. Keep that call generic.
Erasure also loses permission to share unless the existential explicitly
preserves it, as in `any Scored & Send`.

## Who chooses the item type?

**Decision.** Each [cursor](iteration.md) fixes its item type once.
A score cursor produces integers. A database cursor can produce rows.
Use `associatedtype Item` in the trait to name the type each
implementation supplies.

```finch
trait Cursor {
    associatedtype Item

    func next() -> Item?
}

trait Sink {
    associatedtype Input

    func write(_ value: Input)
}
```

The standard [`Cursor` trait requires a class](iteration.md#which-types-can-implement-cursor).
The compiler recognizes that declaration by identity. A library's
unrelated trait named `Cursor` can still accept structs. Ordinary
traits such as `Sink` have no class restriction.

For a generic `C: Cursor`, `C.Item` names the type produced by `C`.
This is an *associated type*. A trait can require a bound on it.
For example, `associatedtype Iter: Cursor` promises that `Iter` has
a `next` method and lets a generic caller name `Iter.Item`.

### Infer the binding once

Match each trait method against its declared signature in the `impl`.
The [score cursor](iteration.md#one-cursor-per-traversal) implements
`next() -> Item?` with `next() -> Int?`. Matching the outer optional
leaves `Int` for `ScoreCursor.Item`. With `String??` the item would be
`String?`. The implementation needs no separate type declaration.

```finch
trait Buffer {
    associatedtype Item

    func read() -> Item?
    func put(_ value: Item)
}
```

An implementation with `read() -> Int?` and `put(_ value: Int)` fixes
`Item` to `Int` in two places. **Reject** one with `put(_ value: String)`
instead. Point to both signatures and show the two inferred types.

Require a unique answer from direct occurrences in explicit method
signatures. An omitted default method supplies no evidence. A bound
like `Iter: Cursor` can check a choice but cannot pick a cursor.
**Reject** a missing binding even when every caller expects `Int`.
Finch has no explicit associated type bindings in an `impl` and no
parameterized traits. Keep the [inference pass](compiler.md#keeping-associated-type-inference-local)
independent of method bodies and callers.

Use a generic method when the choice varies per call. The same
connection can decode a user and then an order with
[`queryOne<T>`](sync.md#one-query-across-three-receivers).

## What a where clause buys us

A function that handles one cursor can name the item directly.
The callback receives the cursor's item type.

```finch
func visit<C: Cursor>(_ cursor: C, _ body: (C.Item) -> Void) {
    while let item = cursor.next() {
        body(item)
    }
}
```

Two independent conformances need a proof that their types agree.
A trailing `where` clause can supply that proof.

```finch
func drain<C: Cursor, D: Sink>(_ cursor: C, into sink: D)
    where C.Item == D.Input {
    while let item = cursor.next() {
        sink.write(item)
    }
}
```

```finch
drain(scores, into: totals)
drain(scores, into: names)
```

Assume `scores` produces integers, `totals` accepts integers and `names`
accepts strings. Accept the first call. **Reject** the second at the
sink argument. Show `C.Item = Int` and `D.Input = String`. Removing the
clause must fail at `sink.write(item)` in the generic body, even when
every existing caller happens to pass compatible types.

A bound can also apply to the item itself.

```finch
func nextScore<C: Cursor>(_ cursor: C) -> Int?
    where C.Item: Scored {
    guard let item = cursor.next() else { return nil }
    return .some(item.points())
}
```

A cursor producing [`Bonus`](traits.md#default-trait-methods) satisfies
this bound. A score cursor producing plain integers does not, assuming
no `Scored` implementation for `Int`. Neither cursor needs to implement
`Scored` itself.

### Limits on constraints

- Keep direct bounds inline, as in `T: Scored & Send`. Reuse one
  generic parameter when two arguments must have the same type.
  **Reject** `where T: Scored` and `where T == U`.
- On a generic function or method, allow a trailing `where` clause
  with comma-separated requirements. An equality must involve an
  associated type. A trait bound must apply to an associated type.
  For [two streams](merge.md#start-with-two-inputs), write
  `where A.Iter.Item == B.Iter.Item, A.Iter.Item: Send`. Either item
  then satisfies `Send`. The order of requirements has no effect.
  To require integer items specifically, write `where C.Item == Int`.
- Allow nested names like `T.Title.Font` when each step has a known
  trait bound. The [theme example](patterns-creation.md#abstract-factory)
  uses `T.Title.Font == T.Body.Font`. Reject ambiguous associated names
  from different traits and contradictory equalities.
- Resolve the base name and labels first. Constraints check the selected
  declaration. They never choose between overloads.
- **Reject** `next()` through `any Cursor` because erasure hides the
  item type. Keep the cursor generic if the caller needs that result.

## A small coherence rule

Only the module declaring a type can write `impl Type` for it. The
block can live in any file in that module. This covers initializers,
static methods and instance methods, even on types with public fields.
See [validated construction](construction.md#protecting-a-validated-value).

Declare a transparent type alias with `typealias Name<T> = Target` (for
example, the prelude's `pub typealias Map<K, V> = Dictionary<K, V>` or a
module-local `typealias Span = geometry.Interval`). An alias introduces no
new nominal identity and leaves module and package ownership unchanged:

```finch
// Module `app` importing `geometry`
import geometry

typealias Span = geometry.Interval

func widthOf(_ span: Span) -> Int {
    span.high - span.low
}
```

Expect `widthOf` to accept any `geometry.Interval` directly because `Span`
and `geometry.Interval` are the same type. **Reject** writing `impl Span { ... }`
in module `app`: the alias preserves `geometry.Interval`'s defining module,
so only module `geometry` may write inherent `impl` blocks for it.

The following package rule applies to `impl Trait for Type` only.
For the first package system, accept only concrete implementations.
The package defining the trait or the nominal type may provide the
implementation. Reject duplicates across the resolved dependency graph.
If both belong to dependencies, introduce a local wrapper type.
An [ordinary struct](conformance.md#a-foreign-trait-and-a-foreign-type)
is sufficient. Its package owns the wrapper even if a dependency owns
the field type. A `typealias` preserves the original owner. Keep imports
acyclic and reject specialization.

Conditional conformances are useful for collections. Before adding them,
specify how the compiler detects overlapping implementations. For example,
a general conformance for `Array<T>` when `T: Scored` can collide with a
specific one for `Array<Bonus>`. Package ownership alone does not settle
that conflict.

The first compiler handles one file. Later package summaries should include
public signatures, layouts, isolation contracts, conformances, and the typed
bodies needed for specialization. A change to an exported generic body must
invalidate code that specialized it even when the signature stayed the same.
Measure rebuilds after editing a private body and after changing a public
enum. Only the latter should force downstream exhaustive matches to be
checked again, assuming no other exported information changes.
