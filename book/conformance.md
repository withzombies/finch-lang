# Wrapper structs, coherence, and erased receivers

*Proposals from exchanges 39–43 and 46–49.* A trait conformance
belongs to a pair of nominal identities. Representation equality does
not imply identity. This lets an application choose a serialization
policy for a library type without choosing it for every dependency.

## One-field structs

**Decision.** Use an ordinary struct to give a value a distinct type.
Finch has no `newtype` keyword. The field name is chosen by the author
and follows the usual rules for labels and visibility.

```finch
struct OrderID { let raw: Int }
struct CustomerID { let raw: Int }

func receipt(_ id: OrderID) -> String { "Order \(id.raw)" }

let label = receipt(OrderID(raw: 42))
```

Expect `"Order 42"`. **Reject** `receipt(CustomerID(raw: 42))` and
`receipt(42)`. Each struct has its own identity, even when the field
names and types match. By contrast, a transparent `typealias`
(`typealias Alias<T> = Target`, such as the prelude's
`pub typealias Map<K, V> = Dictionary<K, V>`) preserves the target's
original nominal identity.

Use the usual [construction and copy rules](construction.md#synthesized-copy).
The required private field `raw` keeps construction and `copy`
module-private even if the wrapper becomes public. This lets the
author require a factory such as [`Port.parse`](construction.md#build-a-complete-value).

## A foreign trait and a foreign type

A one-field struct already implements the **newtype pattern**. Its
defining package owns a distinct type, even when every field comes
from a dependency. That is enough to implement a foreign trait under
the [coherence rule](traits.md#a-small-coherence-rule).

Suppose `Uuid` exports `Uuid.Id` and a separate `Json` package exports
`Json.Serialize`. This is an example of a format-specific library trait.
The same ownership rule applies to [standard encoding](encoding.md).

| Implementation in the application package | Allowed? |
| --- | --- |
| `impl Json.Serialize for Uuid.Id` | No. Both belong to dependencies. |
| `impl Json.Serialize for PublicID` | Yes. The application defines `PublicID`. |
| `impl DisplayID for Uuid.Id` | Yes, if the application defines the trait `DisplayID`. |

Assume no conflicting implementation exists. Declaring a local alias
`typealias LocalId = Uuid.Id` and writing `impl Json.Serialize for LocalId`
is still the first case: the alias resolves to `Uuid.Id`, whose nominal
owner remains package `Uuid`, so the coherence checker **rejects** it
(neither the trait nor the underlying nominal type belongs to this
package). A one-field struct changes the nominal type that appears after
`for`.

```finch
import Uuid
import Json

pub struct PublicID {
    let raw: Uuid.Id
}

impl Json.Serialize for PublicID {
    func toJson() -> String {
        Json.quote(self.raw.canonical())
    }
}

func encode<T: Json.Serialize>(_ value: T) -> String {
    value.toJson()
}

let wrapped = PublicID(raw: id)
let encoded = encode(wrapped)
```

Assume `id` is a `Uuid.Id` in the defining module. The compiler checks
`PublicID: Json.Serialize` at the call. The implementation can read
the private field and call the UUID library. It does not need
`Uuid.Id: Json.Serialize`. **Reject** `encode(id)` if the UUID type has
no such conformance. A second local wrapper may serialize the same
UUID differently without affecting either of the first two types.

A separate wrapper declaration would duplicate these conformance
rules. Ordinary structs also let the library author add representation
fields later while preserving the public factory and methods.

## Explicit method forwarding

**Decision.** A wrapper exposes selected operations with ordinary
methods. Calling a field's method inside the trait implementation
above does not make that method available on the wrapper.

```finch
impl PublicID {
    pub func canonical() -> String { self.raw.canonical() }

    pub func abbreviated(to count: Int) -> String {
        self.raw.abbreviated(to: count)
    }
}

let text = wrapped.canonical()
let short = wrapped.abbreviated(to: 8)
```

**Reject** `wrapped.bytes()` even if `Uuid.Id` later gains a public
`bytes()` method. Also reject `wrapped.raw` from outside the module.
This keeps dependency updates from silently widening the public API.
A forwarding list would introduce another way to declare methods.
Automatic lookup could expose unwanted operations even on read-only
receivers, including methods returning mutable handles.

A method in `impl PublicID` alone cannot satisfy a trait requirement.
Declare the conformance in `impl Trait for PublicID`. That block can
delegate required methods to the wrapped value and use the trait's
[default bodies](traits.md#default-trait-methods) for the rest.
Library trait implementations on the wrapped value stay independent.
The compiler still derives [sharing and cycle facts](markers.md)
from the fields.

Keep conversions explicit. A method transforming a validated string
must either return a string or check the invariant before constructing
another wrapper.

## Optimizing a wrapper

Apply ordinary struct layout and ownership rules. Test whether a
one-field wrapper can use the same registers as its payload and whether
the optimizer removes a forwarding call. Finch promises no special
layout or foreign ABI for these structs. Copying a class field retains
its identity and preserves its task restrictions. Keep the wrapper's
own type ID for conformance lookup even when the stored bits match.

## Resolve an implementation once

For concrete pairs, index package summaries by canonical trait and
nominal type IDs, including the resolved package version. Check the
trait owner and type owner. With acyclic imports only a package able
to name both sides can define a concrete implementation. Reject duplicates
during package checking and validate imported summaries agree. Avoid
treating two dependency versions as the same nominal type.

Enter each [synthesized implementation](reflection.md#requesting-synthesis-without-an-attribute)
(including [bounded generic synthesis](traits.md#supertraits-and-bounded-generic-synthesis))
under the same key a handwritten `impl` would use, expanding synthesis
before coherence checking. Report a conflict between the two at the trait
in the type declaration and at the `impl`, even when they appear in
separate files. This concrete, bounded-generic, and conservative overlap
check is implemented on macOS arm64.

Match methods by name and ordered labels. Require the implementation
to agree on [static or instance dispatch](traits.md#static-trait-methods).
[Infer associated types](compiler.md#keeping-associated-type-inference-local)
from the supplied signatures. Substitute those bindings when validating
each method and selecting any [default body](traits.md#default-trait-methods).
Report a missing requirement if neither exists. Reject an incompatible
replacement at its declaration. Bind `Self` to the conforming type and
resolve calls on `self` against this same conformance. A wrapper can
use the default independently of any implementation on its raw type.

For a generic caller, specialize the selected body with the receiver
and method type arguments. For a method callable through `any`, use
the same selection for its witness slot. A default needs a thunk that
receives the concrete payload and can call the other requirements.
The initial fixed-signature witness table supports `Scored.label()`.
Keep generic methods such as `Queryable.queryOne` on concrete receivers
or named generic parameters until a generic erased call ABI is defined.

```finch
impl<T: Json.Serialize> Json.Serialize for Array<T> {
    func toJson() -> String {
        let parts = self.map { element in element.toJson() }
        return "[" + parts.join(",") + "]"
    }
}
```

This conditional implementation belongs in an eligible owner package.
Match the head `Array<T>`, substitute the element type, and prove its
bound. A blanket head such as `impl<T: Printable> Loggable for T` would
belong only in the trait package. Reject overlapping heads rather
than silently preferring a concrete candidate. Initially reject a pair
unless disjointness is obvious from nominal structure. Detect repeated
obligations and bound recursive expansion. A constant-time table lookup
for a concrete key says nothing about the cost of solving nested bounds.

Check a generic body using declared bounds once. Instantiate layout,
method targets, acyclicity flags, and ARC glue at code generation. Cache
a specialization by definition, concrete arguments, target, compiler
version, and referenced implementation and body fingerprints. Explore
sharing machine code for compatible class references only where method
calls and lifecycle operations are identical or explicitly parameterized.
Two pointer-sized types can need different destructors.

## The four-word existential experiment

Start with the simpler boxed representation in [traits](traits.md).
The alternative on 64-bit targets uses three payload words and one
witness-table pointer. A table contains type identity, layout, lifecycle
hooks, and method thunks with fixed, erased signatures.

| Dynamic value | Contents | Behavior on update |
| --- | --- | --- |
| Small, suitably aligned value | Up to 24 bytes inline | Return a new value. |
| Larger or over-aligned value | One handle to a CoW box | Keep aliases intact when returning a replacement. |
| Class | One identity handle | Preserve identity and mutate under the class access rules. |

Inline field copies and drops still need ownership glue. A visitor for an
inline value enumerates its strong fields. A visitor for a box or class
reports the owning edge to the allocation, whose descriptor visits the
contents. Counting both the handle and its transitive fields as direct
edges corrupts trial deletion.

```text
witness = type_id, layout, copy, destroy, visit_strong, make_shared,
          prepare_transfer, methods[]
```

Under the [struct method rules](construction.md), an erased
call has no hidden receiver writeback. A method returning a concrete
replacement can produce a fresh value. Keep a requirement returning
`Self` generic until Finch defines erasure for it. A class method may
change the object through its identity within the owning task. The
earlier copy-in/copy-out thunk remains in the historical design record.

A bare `any P` can conceal a task-local reference. Use its concrete hooks
and conservatively drain before exclusive transfer. Sharing `any P & Send`
requires a checked shareable implementation and publication of its reachable
storage. Sharing the value gives each task its own binding. It never
authorizes two writers to one mutable slot.

**Tests.** Wrap one UUID in two local types with different encodings.
Reject the alias workaround, a conflicting blanket implementation, and
erasure of a non-shareable class to `any P & Send`. Copy all three
payload forms. Verify a replacement leaves an earlier value snapshot
intact, class identities agree, and a failed update leaves a valid owner.
