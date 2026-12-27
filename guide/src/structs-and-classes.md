# Structs, classes and actors

Choose a record type by deciding who owns the state and which operations may overlap.

- **`struct`** — immutable **value types** for domain data, configuration, messages, and snapshots. Copying a struct produces an independent value.
- **`class`** — **reference types** with identity for stateful objects, caches, open handles, and resources. The rules for sharing depend on their stored fields.
- **`actor`** — a shared reference with isolated fields. One method runs at a time, even when that method parks for I/O.

[Choosing a struct, class or actor](choosing-a-type.md) follows a seat sale
from a value snapshot to a shared client that can fetch prices concurrently.

There is no class inheritance in Finch. Reuse behavior through composition and [traits](traits-and-generics.md).

## Structs and value semantics

Declare a `struct` with stored fields and attach methods in an `impl` block:

```finch
pub struct Trip {
    pub let city: String
    pub let nights: Int
    pub let directOnly: Bool = false
}

impl Trip {
    pub func summary() -> String {
        f"{self.city} for {self.nights} nights"
    }

    pub func extending(by extraNights: Int) -> Trip {
        self.copy(nights: self.nights + extraNights)
    }
}
```

Every `struct` method receives an **immutable** `self`. Instead of mutating a struct in place, methods return a replacement value for the caller to bind or assign:

```finch
# pub struct Trip {
#     pub let city: String
#     pub let nights: Int
#     pub let directOnly: Bool = false
# }
# impl Trip {
#     pub func extending(by extraNights: Int) -> Trip {
#         self.copy(nights: self.nights + extraNights)
#     }
# }
let rome = Trip(city: "Rome", nights: 3)
let longerRome = rome.extending(by: 2)
let paris = rome.copy(city: "Paris")

assert(rome.nights == 3)
assert(longerRome.nights == 5)
assert(paris.city == "Paris" && paris.nights == 3)
```

Because `rome` never changes underneath you, passing `rome` to a helper function or to parallel tasks can never cause aliasing surprises.

## Computed properties

A stored property holds a value. A computed property runs its getter each
time you read it. The getter can use local variables and closures just as
a method can. Only the stored properties appear in the generated initializer.

```finch
struct Meter {
    let samples: [Int]

    var total: Int {
        var sum = 0
        self.samples.forEach { value in sum += value }
        return sum
    }
}

let meter = Meter(samples: [1, 3, 5])
precondition(meter.total == 9)
precondition(meter.total == 9)
```

The closure updates the getter's local `sum`. Each read starts with a fresh
zero, so both reads produce `9`.

**Reject** `var total: Int { "nine" }` returns a string where the declaration
promises an integer. A stored property and a getter also cannot both be
named `total` on the same type. A read must select a single declaration.

A trait can [require a property](traits-and-generics.md#properties-in-a-trait).

## Memberwise construction and synthesized `copy`

When a `struct` does not define an explicit `init`, the compiler automatically generates two operations for it:

1. **A memberwise initializer** whose labeled parameters match the declared fields in order. Any field with a default value (like `directOnly: Bool = false`) may be omitted at the call site. [A default is a constant](#defaults-of-struct-fields).
2. **A labeled `.copy(...)` method** where every parameter is optional. Any field you pass gets the new value; every omitted field keeps its value from `self`.

### A closure after the parentheses

A field can hold a function. The generated initializer of a struct or a class takes
the first closure after the parentheses for that field, without its label, exactly as
[a call of a function does](functions-and-closures.md#trailing-closures):

```finch
struct Step {
    let name: String
    let times: Int = 1
    let run: (Int) -> Int
}

func main() {
    let double = Step(name: "double") { n in n * 2 }
    let labeled = Step(name: "square", times: 2, run: { n in n * n })
    print(f"{double.name} {double.run(5)}")   // double 10
    print(f"{labeled.name} {labeled.run(5)}") // square 25
    let again = double.copy(name: "again")
    print(f"{again.name} {again.run(7)}")     // again 14
}
```

Inside the parentheses the label stays required, so `Step(name: "double", { n in n * 2 })`
is an error. `copy` names every field that it replaces: write
`step.copy(run: { n in n * 3 })`.

**Reject** a wrong label before the closure. Finch reports `E0236` at `title: "double"`,
the argument that fits no field, and says that it expected `name:`.

```finch,compile_fail
struct Step {
    let name: String
    let run: (Int) -> Int
}

func main() {
    let step = Step(title: "double") { n in n * 2 }
    print(step.run(2))
}
```

### Defaults of struct fields

The default of a struct field is [a constant](actors-locks-and-cleanup.md#what-a-constant-can-hold).
Besides numbers and text it can be a list, a dictionary, an enum case or another struct:

```finch
struct Limit: Debug { let most: Int = 5; let name: String = "usual" }

struct Rates: Debug {
    let sizes: [Int] = [180, 360, 720]
    let limit: Limit = Limit(most: 1)
}

func main() {
    print(f"{Rates()!r}")
    print(f"{Rates(sizes: [90]).sizes!r}")
}
```

A constant runs no code of your program. So building a struct never waits or fails because
of a field that you left out. The value is built for each new struct, as if you had written it
there. Prefer a function that returns the struct if a default would have hundreds of parts.

A `Set` is no constant, not even an empty one, so `let tags: Set<String> = []` is `E0301` in a
struct. Leave the default out and give the type a function that builds the empty value:

```finch
struct Bird {
    let name: String
    let tags: Set<String>
}

impl Bird {
    static func named(_ name: String) -> Bird { Bird(name: name, tags: []) }
}

func main() {
    let bird = Bird.named("wren")
    precondition(bird.tags.isEmpty)
    precondition(bird.copy(tags: ["small"]).tags.count == 1)
}
```

If the struct needs the default itself, use `collections.OrderedSet<String>`, which takes `= []`.
The field of a class or actor takes `= []` for a `Set` too, because its default runs for each
object. A parameter needs a second function, or the caller passes `[]`.

**Reject** a default that needs an object. Copies of a struct share the objects in it, so
the code that builds the struct should pass the object. Finch reports `E0301` at the part
that is not constant.

```finch,compile_fail
class Tally { var count: Int = 0 }
struct Room { let tally: Tally = Tally() }
```

**Reject** a default that needs itself. Finch reports `E0302`.

```finch,compile_fail
struct Tree { let kids: [Tree] = [Tree()] }
```

With `[Tree(kids: [])]` the value ends, and Finch accepts it.

### Visibility rules for generated operations

For a `pub struct`, when are the generated memberwise initializer and `.copy(...)` public?

- **All fields public, or every private field has a declaration default:** Both the generated initializer and `.copy(...)` are `pub`. Private fields are hidden from the public signatures, initialized from their defaults on construction, and preserved untouched on `.copy(...)`.
- **Any private field has no default:** The generated initializer and `.copy(...)` remain **module-private** so external callers cannot supply invalid internal state.

```finch
import time

pub struct RequestConfig {
    pub let host: String
    pub let timeout: time.Duration = time.Duration.seconds(5)
    let internalRevision: Int = 1   // private with default -> hidden from callers
}
```

Callers in another module can write `RequestConfig(host: "api.example.com")` and `cfg.copy(timeout: time.Duration.seconds(1))` without ever seeing `internalRevision`.

## Constants of a type with `static let`

Put a constant that belongs to a type in its `impl`, and read it through the type:

```finch
struct Bird: Equatable, Debug { let name: String; let weight: Float64 }

impl Bird {
    pub static let heaviest = Bird(name: "bustard", weight: 18.0)
    pub static let kinds = 11_000

    func isHeaviest() -> Bool { self == Self.heaviest }
}

func main() {
    precondition(Bird.heaviest.isHeaviest())
    print(f"{Bird.kinds} kinds")
}
```

It works for structs, classes, actors and enums. The value follows the rules of
[a module constant](actors-locks-and-cleanup.md#what-a-constant-can-hold). Without `pub` the
constant is private to its module. In a generic type, name the arguments when you
read it, as in `Page<Int>.size`. A constant whose type names a parameter, such as `T?`, needs
`impl<T: Send>`, because all tasks can read it.

**Reject** a value that is not constant, an `Atomic` and a `Service`. Keep state of the process
at [the top level of a module](actors-locks-and-cleanup.md#state-of-the-process), where a
reader can find all of it. Finch reports `E0405`.

```finch,compile_fail
import sync

struct Bird { let name: String }

impl Bird {
    static let seen = Atomic(0)
}
```

### Names that a constant can share

A constant can have the name of a field, because `bird.weight` belongs to a value and
`Bird.weight` to the type. It can also have the name of a `static func` that needs an argument:

```finch
struct Column { let name: String }

impl Column {
    static let order = Column(name: "order")
    static func order(by names: [String]) -> String { names.join(", ") }
}

func main() {
    print(Column.order.name)
    print(Column.order(by: ["name", "weight"]))
}
```

**Reject** the name of an enum case, of another `static let` and of a `static func` that you can
call without arguments. `Setting.key` and `Setting.key()` would be easy to confuse. Finch
reports `E0230`:

```finch,compile_fail
trait Model { static func key() -> String }
struct Setting: Debug { let value: Int }

impl Model for Setting { static func key() -> String { "id" } }

impl Setting {
    static let key = "setting"
}
```

```text
error[E0230]: `static let key` has the name of a static function of trait `Model` that needs no argument
  = help: choose another name for the constant, such as `settingKey`
```

So a trait that gets such a function later can break a type that has a constant with this
name. Give the function a parameter, or pick a name that no implementing type uses.

## Enforcing invariants: explicit `init` vs. validating factories

When a struct must uphold an invariant — such as a valid TCP port in `1...65535` — you have two clean patterns.

### Pattern 1: Static validating factory (recommended for fallible validation)

Keep the stored field private with no default so external callers cannot bypass validation, and provide a `pub static func` factory returning `Result`:

```finch
pub enum PortError: Equatable, Debug {
    case outOfRange(Int)
}

pub struct Port: Equatable, Debug {
    let value: Int
}

impl Port {
    pub static func parse(_ raw: Int) -> Result<Port, PortError> {
        if raw < 1 || raw > 65535 {
            return .err(.outOfRange(raw))
        }
        return .ok(Port(value: raw))
    }

    pub func number() -> Int {
        self.value
    }
}
```

Adding a static factory does **not** disable generated construction inside the defining module, so `Port.parse` can still call `Port(value: raw)` cleanly while outside modules must go through `Port.parse(_:)`.

### Pattern 2: Explicit `init`

If construction is infallible and needs custom setup logic, write an explicit `init` inside the `impl` block:

```finch
pub struct NormalizedTag {
    pub let value: String
}

impl NormalizedTag {
    pub init(_ raw: String) {
        self.value = raw.trimmed().lowercased()
    }
}
```

Writing an explicit `init` suppresses **both** the synthesized memberwise initializer and synthesized `.copy(...)`. Every stored field without a declaration default must be initialized on every path through `init`, and a `let` field that already has a declaration default is already initialized (you cannot reassign it inside an explicit `init`).

Once every field has a value, the initializer can return early or use `self`
as a whole, also in a branch or a loop:

```finch
class Account {
    let name: String
    var limit: Int
    var log: [String] = []
}

impl Account {
    init(_ name: String) {
        self.name = name
        self.limit = 10
        if name.isEmpty {
            self.note("no name")
            return
        }
        self.limit = 20
    }

    func note(_ text: String) { self.log = self.log.appending(text) }
}

func main() {
    precondition(Account("Ada").limit == 20)
    precondition(Account("").log == ["no name"])
}
```

**Reject** the use of `self` below. Only one path has set `limit` there, and
the other sets it after the branch. `E0326` points to `self`. Set the field
before the `if`, or call `note` after the last assignment.

```finch,compile_fail
class Account {
    var limit: Int
}

impl Account {
    init(_ name: String) {
        if name.isEmpty {
            self.limit = 10
            self.note()
        }
        self.limit = 20
    }

    func note() { print(self.limit) }
}
```

## Classes: identity and mutable state

Use a `class` when an object represents a single mutable entity with identity — such as an in-memory cache, a parser cursor, or an open file handle:

```finch
class Counter {
    var total: Int = 0
}

impl Counter {
    func increment(by step: Int = 1) {
        self.total += step
    }

    func value() -> Int {
        self.total
    }
}

func main() {
    let a = Counter()
    let b = a          // `a` and `b` refer to the SAME Counter instance
    a.increment(by: 5)
    b.increment(by: 2)
    assert(a.value() == 7 && b.value() == 7)
}
```

Assigning `let b = a` copies the **reference**, not the object. Mutations through `b` are visible through `a`.

A class with a `var` field stays with one task at a time. Use `move` to hand it to a child. A class with only `let` fields can be shared when each field is shareable. Use an `actor` when callers need to update the same state in turns. See [Task isolation and `move`](isolation-and-sending.md).

### Defaults of class and actor fields

A field of a class or an actor belongs to one object. Its default runs each time an object is
made, so it can be any expression. Every counter here gets a lock of its own:

```finch
class Counter {
    let hits: Mutex<Int> = Mutex(0)
}

func main() {
    let a = Counter()
    let b = Counter()
    a.hits.withLock { n in (n + 5, ()) }
    print(f"{b.hits.withLock { n in (n, n) }}")
}
```

It prints `0`. The arguments that you pass run first. Then the defaults of the other fields
run in the order of the fields. If the class has an `init` that you wrote, all defaults run before
its body. A default cannot use the other fields or `?`.

**Reject** a default that makes an object of its own class, directly or through the default of
another class. It would need the same default again. Finch reports `E0302`.

```finch,compile_fail
class Page { let next: Page = Page() }
```

Make the field optional with the default `nil`. Finch does not find a circle that goes through
a function. That program ends when its stack is full.

### Copying a struct that holds a class

Copying a `struct` copies each field according to its type. A string
label has value semantics. A class field refers to the same object in
both copies.

```finch
class Counts { let sequence: Atomic<Int> }

struct Logger {
    let target: String
    let counts: Counts
}

func main() {
    let app = Logger(target: "app", counts: Counts(sequence: Atomic(0)))
    let db = app.copy(target: "db")
    assert(app.target == "app" && db.target == "db")
    print(app.counts.sequence.add(1))  // 1
    print(db.counts.sequence.add(1))   // 2
}
```

The loggers have separate settings and share a sequence.
**Reject** declaring `let sequence: Atomic<Int>` directly on `Logger`.
Every struct must be copyable, and the counter has one owner. A class
or actor can own [a mutex or atomic](stdlib/sync.md#owning-and-borrowing-synchronization-storage)
in a fixed `let` field.

A stored closure also keeps references to what it captured. Both copies
would change the same `var`, so a struct with a plain function field stays
on one task. A field of type `((Int) -> Int) & Send` accepts only a closure
that [several tasks can call](functions-and-closures.md#storing-a-closure-that-several-tasks-call).

## Actors keep a decision in one turn

Suppose two tasks each want a ticket number from the same counter.
Calling `increment()` and then `value()` leaves a gap. The second task
could increment the counter before the first task reads it. Both could
receive number 2.

Give the actor a method that updates the counter **and returns the
assigned number**. The whole method runs before another caller gets a
turn. The helper `issue` takes a plain `Counter`, just as it would for
a class with the same method.

```finch
actor Counter {
    var total: Int = 0
}

impl Counter {
    func next() -> Int {
        self.total += 1
        return self.total
    }
}

func issue(_ counter: Counter) -> Int {
    counter.next()
}

func main() {
    let counter = Counter()
    par let first = issue(counter)
    par let second = issue(counter)
    precondition(first != second)
    precondition(first + second == 3)
}
```

For this single integer a [shared class with an atomic](choosing-a-type.md#when-an-atomic-is-enough)
can implement `next()` with one call to `add(1)`. An actor is useful
when an operation has several steps that must stay together, such as
checking a price, selling a seat and changing the next price.
Keep slow work that can overlap [outside the turn](choosing-a-type.md#a-class-can-own-an-actor).

## Breaking reference cycles with `weak var`

Finch uses Automatic Reference Counting (ARC) to reclaim class instances as soon as their last strong reference disappears. If two objects point strongly to each other — for example, a parent node and a child node — they form a strong reference cycle.

Break parent/back-pointer cycles with `weak var` on a stored class property whose type is an optional class reference:

```finch
class Node {
    let name: String
    var children: [Node]
    weak var parent: Node? = nil
}

impl Node {
    func parentName() -> String {
        guard let p = self.parent else {
            return "<root>"
        }
        return p.name
    }
}
```

Key rules for `weak var`:

- `weak var` is allowed **only** on stored `class` properties holding an optional class reference (`T?`). You cannot write `weak` on a `struct` field, local variable, function parameter, or closure capture.
- Reading a `weak var` returns an ordinary strong optional (`Node?`). If the target has already been deallocated, the read yields `nil`.

A named strong reference keeps its object alive through its block, even
after the last line that reads the name. Replacing the binding, moving it,
or leaving its block gives up that reference. A loop body has a fresh set
of bindings on each iteration. Both `break` and `continue` leave the body.

```finch
class Ticket { let number: Int }
class Window { weak var current: Ticket? = nil }

func main() {
    let window = Window()
    for n in 1...3 {
        assert(window.current.isNone)
        let ticket = Ticket(number: n)
        window.current = .some(ticket)
        assert(window.current?.number == .some(n))
    }
    assert(window.current.isNone)
}
```

Here the window never owns a ticket. Saving `window.current` in a variable
outside the loop would keep that ticket alive until the saved reference
also goes away. Reading just its number leaves no extra owner.

If both directions are strong, the last outside reference can disappear
while the objects still keep each other alive. Finch collects unreachable
groups. A task checks batches of possible cycles as it runs and drains
pending checks before handing a result back to its parent. A parked
task keeps its own list. An earlier check may leave a group alive because
a local binding, a return value or another object still reaches it.

A cycle can also pass through objects that several tasks share. Such a cycle
needs a mutex or an actor, because nothing else that tasks share can change:

```finch
import sync

class Room { let door: sync.Mutex<Room?> }

func connect() {
    let kitchen = Room(door: sync.Mutex(nil))
    let hall = Room(door: sync.Mutex(.some(kitchen)))
    _ = kitchen.door.update { _ in .some(hall) }
}

func main() {
    for _ in 0..<10_000 { connect() }
}
```

After `connect` returns, no task can reach the two rooms, and Finch frees
them while the program runs. The other tasks keep running. A program that
keeps making cycles needs memory for the objects in use and for several
thousand dead ones. A task that makes them very fast
[pays for the search](for-language-implementers.md#what-if-other-tasks-can-reach-the-group),
usually for less than a millisecond at a time. A weak link costs nothing of
this.

One kind of cycle is not reclaimed yet: a class or an actor that stores a
stream whose closures or source refer back to it. Store the values, or make
the stream when it is needed.

This makes two timing guarantees worth separating. A weak reference
becomes `nil` when its target is reclaimed. Losing the last outside
reference to a cycle need not reclaim it on that line. Use a weak link
for an observer and a [managed operation](stdlib/resource-lifetimes.md)
when cleanup must finish at a particular point.

## Deterministic final cleanup with `Drop`

When a class owns a resource that must be released when its last strong reference goes away, the defining module can implement the `Drop` trait:

```finch
class TempReservation {
    let id: Int
    let releaseCount: Atomic<Int>
}

impl Drop for TempReservation {
    func drop() {
        _ = self.releaseCount.add(1)
    }
}
```

An object that only a local binding refers to ends when its block ends. In
a loop that is the end of each turn, also after `continue`, `break` or
`return`. A closure keeps the objects that it uses. The closure in
`withScope { ... }`, `scoped { ... }` or `items.map { ... }` ends with that
call, so it does not keep an object any longer than its block.

Keep three safety rules in mind when implementing `Drop`:

1. **Acyclic classes only.** The compiler only allows `impl Drop` for classes proven not to reach strong reference cycles, ensuring `drop()` runs deterministically on final strong release (after weak references are zeroed and before fields are torn down).
2. **Non-blocking, infallible cleanup.** `drop()` obeys the same static checks as `scoped`'s `onExit` block: it must perform bounded, infallible work without suspending, blocking, or spawning tasks, and it cannot resurrect `self`.
3. **Choose who owns cleanup.** A file closes when the last file or
   reader reference goes away. Use [`file.use`](files-and-networking.md#when-does-the-file-close)
   or `io.withFile` to close it at a specific point. Prefer `withLock` and
   `withPermit` for synchronization. When designing a resource with its
   own cleanup rule, implement that rule once in a method using
   [`scoped`](actors-locks-and-cleanup.md#scoped-cleanup-with-scoped--onexit).

### Cleanup for a particular type argument

An implementation for `Ticket<Int>` runs only for that type. Here each
call to `retire` returns with no remaining owner of its ticket.

```finch
let released = Atomic(0)
class Ticket<T> { let value: T }

impl Drop for Ticket<Int> {
    func drop() { _ = released.add(self.value) }
}

func retire<T>(_ ticket: Ticket<T>) {}

func main() {
    retire(Ticket<String>(value: "guest"))
    assert(released.read() == 0)
    retire(Ticket<Int>(value: 3))
    assert(released.read() == 3)
}
```

Finch follows strong references in stored fields and enum payloads.
A weak link or a type parameter that never appears in storage adds no
strong reference.

**Reject** an implementation of `Drop` for `Ticket<Link>` if
`class Link { var next: Link? = nil }`. Two links can keep each other
alive. The ticket's `value` can reach that cycle. For the same reason,
`impl<T> Drop for Ticket<T>` cannot promise safe cleanup for every `T`.

Next, learn how Finch models alternatives and optional values safely in [Enums, Optionals, and Pattern Matching](enums-and-matching.md).
