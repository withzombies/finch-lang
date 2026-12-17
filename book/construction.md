# Construction, methods, and mutation

## Build a complete value

**Decision.** Every stored field must have a value when construction
succeeds. A declaration can supply it. Otherwise the initializer must
supply it on every successful path. This applies to structs and classes,
including private fields. For an optional, write `= nil` or supply a
value during construction. An optional type alone gives no default.

Unless the author writes an initializer body, Finch synthesizes a
memberwise initializer. Its labels follow stored field order. The
defining module can supply required private fields directly. For
structs, Finch [infers public construction](#exporting-a-plain-record)
from the declaration. Generated class initializers stay module-private.

```finch
struct Endpoint {
    let host: String
    let port: Int
}

let endpoint = Endpoint(host: "localhost", port: 8080)
```

No `init` line is needed here. For validation, a named factory in an
`impl` can return a `Result`. A factory is an ordinary `static func`,
so the module keeps its generated initializer.

```finch
pub struct Port {
    let value: Int
}

impl Port {
    pub static func parse(_ value: Int) -> Result<Port, PortError> {
        if value < 1 || value > 65535 {
            return .err(.outOfRange)
        }
        return .ok(Port(value: value))
    }
}
```

Assume a public `PortError` enum. The private field `value` has no
default, so only this module can call `Port(value:)`. Importers use
`Port.parse(443)`. The factory lets a module add private representation
fields without changing every caller.

## Defaults on immutable fields

**Decision.** For a struct with a generated memberwise initializer,
a `let` field's default supplies the default argument for its label.
Choose the supplied value or the default, then initialize the field
once. This applies whether or not the struct requests `Decode`.

```finch
pub struct RetrySettings {
    pub let retries: Int = 3
}

let standard = RetrySettings()
var custom = RetrySettings(retries: 5)
let saved = custom.copy()
let changed = custom.copy(retries: 7)
```

Expect `standard.retries` to be 3, `custom.retries` and `saved.retries`
to be 5, and `changed.retries` to be 7. **Reject** `custom.retries = 7`.
The `var` binding permits replacing the whole value with `custom = changed`.
The field stays immutable within each value.

A public default such as `pub let version: Int = 1` allows callers to
choose version 2. To fix the version at 1, give the struct an
[explicit initializer](#setting-a-private-let-once) that takes no
version argument. [Private labels](#private-fields-and-explicit-initializers)
stay out of the public initializer and `copy`.

## Synthesized copy

Finch synthesizes `copy` alongside a struct's memberwise initializer.
Name just the fields that change. The result is a new value of the
same type, so even a `let` field can receive a new value.

```finch
struct User {
    let id: Int
    let name: String
    let active: Bool
}

let user = User(id: 42, name: "Ryan", active: false)
let updated = user.copy(active: true)
var current = updated
current = current.copy(name: "Rye")
```

`user` stays inactive. Both `updated` and `current` are active, and
only `current` has the new name. All three have ID 42.

- Omitted fields come from the receiver. `user.copy()` preserves every
  field. Field initializers never run again. For an optional field,
  passing `nil` explicitly clears it.
- Supply field labels in declaration order, skipping any unchanged
  fields. **Reject** `user.copy(true)`, repeated or unknown labels,
  and `user.copy(active: true, name: "Rye")` for reversing the order.
- Evaluate the receiver once, then supplied arguments once from left
  to right. Finish construction before assigning the result. In
  `p = p.copy(x: p.y, y: p.x)`, both reads see the original point.

The copy is shallow. Arrays preserve value semantics through copy on
write. A class field keeps its identity, so both values can observe
changes to that object within the same task. The usual [isolation
checks](isolation.md) still apply. Classes have no synthesized `copy`.
Copying a struct that holds a [file](resources.md) retains a reference
to the same open file, including its current position.

**Visibility.** Generated `copy` has the same visibility as the
generated initializer. **Reject** `port.copy(value: 0)` outside the
defining module for the same reason as `Port(value: 0)`.

## Exporting a plain record

**Decision.** Finch automatically exports a struct's memberwise
initializer and `copy` together when all three conditions hold.

- The struct is `pub`.
- Every private stored field has a declaration default.
- The type has no explicit initializer.

Declare each field once. Public stored fields supply the public labels
in declaration order. Private fields and computed properties supply
none. No extra declaration is needed.

```finch
// geometry/model.finch
pub struct Point {
    pub let x: Int
    pub let y: Int
}
```

```finch
// Another module
import geometry

let start = geometry.Point(x: 3, y: 4)
let end = start.copy(y: 8)
print(start.y)
print(end.y)
```

Expect `4` then `8`. Renaming `x` in the struct changes the label in
both signatures. Record the generated signatures in the module summary.
Recheck importers when a label, argument type, default or visibility
changes.

### Protecting a validated value

A public struct with two readable bounds qualifies for automatic
construction. A named factory alone leaves both generated operations
available. To require validation, give the type a module-private
initializer. Its presence suppresses both generated operations.

```finch
// geometry/interval.finch
pub struct Interval {
    pub let low: Int
    pub let high: Int
}

impl Interval {
    init(low: Int, high: Int) {
        self.low = low
        self.high = high
    }

    pub static func create(low: Int, high: Int) -> Result<Interval, RangeError> {
        if low > high { return .err(.invalidRange) }
        return .ok(Interval(low: low, high: high))
    }
}
```

Assume a public `RangeError` enum with an `invalidRange` case.
Calling `geometry.Interval.create(low: 9, high: 2)` returns
`.err(.invalidRange)`. Importers can read both bounds of a valid
interval. **Reject** direct construction such as
`geometry.Interval(low: 9, high: 2)` because the initializer is private.
**Reject** `interval.copy(low: 9)` because the explicit initializer
suppresses fieldwise `copy`. Ordinary assignment still copies the value.

**Reject** this entire block in a sibling module, even in the same package.

```finch
import geometry

impl geometry.Interval {
    init(unchecked: Int) {
        self.low = 9
        self.high = 2
    }

    func width() -> Int {
        return self.high - self.low
    }
}
```

Only `geometry` can add [inherent implementations](traits.md#a-small-coherence-rule)
to `Interval`. Removing the initializer still leaves an invalid block.
The client can write a free function or implement a local trait using
the public bounds. Neither grants permission to initialize stored fields.

Removing the private initializer in `geometry` would let clients bypass validation. Review
the generated API when removing an initializer, publishing the last
required private field or giving it a default.

## Private fields and explicit initializers

**Decision.** A private field with a default stays out of the
public initializer and `copy`. Fresh construction uses the default.
Copying preserves the value the instance has now.

```finch
// issues/ticket.finch
pub struct Ticket {
    pub let title: String
    let formatVersion: Int = 1
    var revision: Int = 0
}
```

```finch
// Another module
import issues

let ticket = issues.Ticket(title: "Fix login")
let renamed = ticket.copy(title: "Fix sign-in")
print(renamed.title)
```

Expect `"Fix sign-in"`. Both tickets start with format version 1 and
revision 0. If the module returns a ticket already at revision 7,
renaming it preserves 7. **Reject** an importer supplying `revision:`
or `formatVersion:` to either call. Both labels are private.

Remove `= 0` from `revision` and the struct remains valid. Its
generated initializer and `copy` become module-private. **Reject**
both client calls above. The defining module can still construct a
ticket by supplying the revision. For public construction, write an
explicit public initializer or offer a factory like `Port.parse`.

### Setting a private let once

A private `let` can depend on caller input without exposing the
stored value as a parameter. The initializer can compute it directly.
Here is the proposed spelling.

```finch
pub struct RetryPolicy {
    let limit: Int
}

impl RetryPolicy {
    pub init(interactive: Bool) {
        if interactive {
            self.limit = 1
        } else {
            self.limit = 5
        }
    }

    pub func allows(retry: Int) -> Bool {
        retry > 0 && retry <= self.limit
    }
}

let policy = RetryPolicy(interactive: true)
print(policy.allows(retry: 2))
```

Expect `false`. Both branches initialize `limit` exactly once. This
first assignment is legal even though ordinary struct methods have
immutable receivers. **Reject** deleting the `else` branch. The
initializer could then return without setting `limit`. Also reject
reading an unset field or letting a partially initialized `self`
escape through a call or closure.

**Explicit initializers.** With a handwritten initializer, a declaration
such as `let limit: Int = 5` initializes the field before the body runs.
**Reject** assigning it again in `init`. To offer callers a choice,
write `let limit: Int` with `pub init(limit: Int = 5)` and assign
`self.limit = limit` once. The [generated initializer](#defaults-on-immutable-fields)
provides this choice automatically for plain structs. A `var` must
also have a value before construction succeeds.

An explicit initializer replaces the generated signature. **Reject**
`RetryPolicy(limit: 5)` for the example above. Generate fieldwise
`copy` only alongside a synthesized memberwise initializer, so
`policy.copy(limit: 5)` cannot bypass the policy. Ordinary assignment
such as `let saved = policy` still works.

Use a named update method if changing one field must recompute
another. For example, if a rename must increment the revision, use
an [explicit initializer](#protecting-a-validated-value) and a named
rename method. The compiler cannot infer that relationship from the
defaults.

## Prefer builders for configuration

A builder is an ordinary type. Use one when there are several optional
settings or relationships between fields. Keep the finished value
immutable. A builder method can return a new value so even intermediate
bindings can be constants.

```finch
struct ServerConfig {
    let host: String
    let port: Port
}

struct ServerBuilder {
    let host: String
    let port: Int
}

impl ServerBuilder {
    func withPort(_ value: Int) -> ServerBuilder {
        self.copy(port: value)
    }

    func build() -> Result<ServerConfig, PortError> {
        let port = Port.parse(self.port)?
        return .ok(ServerConfig(host: self.host, port: port))
    }
}

let base = ServerBuilder(host: "localhost", port: 8080)
let admin = base.withPort(9090).build()
```

The base still has port 8080. The builder may contain intermediate
values that would be invalid in a finished configuration. Run validation
in the factory or `build`. The compiler needs no special builder feature.

## Who changes a struct?

Struct parameters and `self` are immutable bindings. A method returns
an updated value and the caller decides whether to keep both values or
replace a writable binding. Finch has no `mutating` keyword or implicit
writeback, including through a trait method.

```finch
struct Counter {
    var count: Int
}

impl Counter {
    func incremented() -> Counter {
        self.copy(count: self.count + 1)
    }
}

let original = Counter(count: 0)
var current = original
current = current.incremented()
let next = current.incremented()
```

The counts are 0, 1, and 2 respectively. A method that returns a value
works on either a `let` or a `var`. Direct assignment such as
`current.count += 1` also works because the binding and field are
writable. **Reject** assigning to `original.count`, assigning to
`self.count` inside the method, or silently discarding the result
of `current.incremented()`. A `let` field can be given a different value
when constructing a replacement struct, but cannot be edited in place.

For the [batch of samples](values.md), carry the ID forward implicitly.

```finch
impl Batch {
    func adding(_ sample: Int) -> Batch {
        self.copy(samples: self.samples.appending(sample))
    }
}
```

A proposed library convention names value-returning methods
`incremented`, `adding`, or `withPort`. There is no automatic assignment
of a method's return value. A fallible update such as
`batch = batch.validated()?` replaces the binding only on success.
This does not undo side effects on referenced objects.

## Boxing and storage reuse

A compiler can box a value privately, share immutable backing storage,
and copy on write. Copies must still behave independently. A box that
allows two aliases to observe the same writes instead implements
reference semantics. Express that choice using a class. A class with a
`var` field can mutate that field through a `let` binding. It cannot
rebind the caller's variable. Class instances stay within their owning
task unless transferred exclusively.

For `items = items.appending(item)`, first evaluate inputs safely.
When the original has no later observer, the optimizer can hand its
claim to the implementation, check uniqueness, and reuse buffer capacity.
If a snapshot exists, preserve it. A naive copy for each append makes
a growing loop quadratic. Benchmark unique and aliased appends separately,
and verify identical results with optimization disabled. A private
implementation box must never force application code to use identity.

## Compare the tradeoffs

| Model | How a caller observes an update |
| --- | --- |
| [Swift methods](https://github.com/swiftlang/swift-book/blob/main/TSPL.docc/LanguageGuide/Methods.md) | A `mutating` method can change the receiver. It needs a writable value. |
| [Rust methods](https://doc.rust-lang.org/book/ch05-03-method-syntax.html) | `&mut self` permits an exclusive update. A method taking `self` can also produce a replacement. |
| [Go methods](https://go.dev/doc/faq#methods_on_values_or_pointers) | A pointer receiver can update the original struct. [Slice append](https://go.dev/doc/effective_go#append) returns a slice for the caller to keep. |
| [Kotlin data classes](https://kotlinlang.org/docs/data-classes.html#copying) and [Scala case classes](https://docs.scala-lang.org/tour/case-classes.html) | `copy` constructs a new instance with selected changes. It is shallow, so reference fields can still alias. |

**Nested update test.** Given a profile with a `let user: User` field,
evaluate `profile.copy(user: profile.user.copy(active: true))`. Check
that the earlier profile still contains the inactive user. Long paths
repeat field names. A domain method like `profile.activated()` can keep
that repetition inside the type.
