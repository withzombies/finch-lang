# Deriving serializers and debug descriptions

**Goal.** Let a type author request a serializer or debug description
without maintaining a second list of fields. The compiler already knows
the fields, enum cases, and types. How much of that information needs to
be exposed to Finch programs?

## Start with compiler synthesis

**Decision.** List the traits Finch should synthesize after the
type name. Start with `Encode` and `Debug` on concrete structs and
enums. Format libraries supply encoders through ordinary traits.
The initial design needs no public reflection API.

```finch
import Json

struct Point: Encode, Debug {
    let x: Int
    let y: Int
}

let point = Point(x: 3, y: 4)
let json = Json.encode(point)?
let description = point.debugDescription()
```

Assume an enclosing function returning a compatible `Result`. Expect
`{"x":3,"y":4}` and `Point(x: 3, y: 4)`. Changing the debug description
should leave the encoded data alone.

The following two blocks illustrate the compiler's expansion.
Writing them alongside the list on `Point` would declare duplicate
implementations. The first uses the [encoder contract](encoding.md#the-standard-library-contract).

```finch
impl Encode for Point {
    func encode<E: Encoder>(to encoder: E) -> Result<Void, EncodeError> {
        encoder.beginRecord("Point")?
        encoder.field("x", value: self.x)?
        encoder.field("y", value: self.y)?
        return encoder.endRecord()
    }
}
```

Here the encoder is a handle to an output destination. Its field method
accepts any value with an `Encode` implementation. Nested records use
their own implementations. A JSON encoder quotes names and writes object
syntax. A binary encoder can use field order and omit names from its
output if its format defines that convention. Both reuse the same
generated body. Neither needs to enumerate the fields of an arbitrary
Finch type. A format with a different data model can require a custom
implementation.

The separate debug implementation can be as simple as this.

```finch
impl Debug for Point {
    func debugDescription() -> String {
        let x = self.x.debugDescription()
        let y = self.y.debugDescription()
        return "Point(x: " + x + ", y: " + y + ")"
    }
}
```

The compiler emits ordinary typed field accesses and calls. For an enum,
generate an exhaustive `match` and visit only the active payload. There
is no runtime lookup by field name, general reflection table, or execution
of a library's code during compilation. Generated code can still contain
names as literals and perform ordinary I/O and allocation at runtime.

## Requesting synthesis without an attribute

The list after the type name requests a complete implementation for
each listed trait. Omit a trait to write its implementation by hand
or leave the type without that conformance. For example, the
[`User` declaration](#redact-the-token-and-encode-the-user) asks for
`Debug` and supplies `Encode` separately.

```finch
enum Lookup: Debug {
    case found(Int)
    case missing
}
```

The generated method matches both cases. It calls the integer's
debug method only for `.found`. **Reject** `Json.encode(result)` for
a `Lookup` value named `result`. Neither the payload's conformance
nor the request for `Debug` grants `Encode`.

- **Reject** `struct Point: Debug, Debug` and a handwritten
  `impl Debug for Point` alongside `struct Point: Debug`. Apply the
  [same duplicate checks](conformance.md#resolve-an-implementation-once)
  across files. Identify both declarations in the diagnostic.
- **Reject** `struct Bonus: Scored`. The compiler has no synthesis
  rule for that trait. Use [`impl Scored for Bonus`](traits.md).
  Resolve standard traits by declaration identity. A library trait
  named `Debug` gets no compiler support.
- **Reject** `impl Debug for AccessToken {}`. Removing the redaction
  method leaves a missing requirement. An empty `impl` uses ordinary
  [trait defaults](traits.md#default-trait-methods) and never requests
  synthesis.

A colon in a generic bound such as `T: Encode` requires an existing
conformance. The list on a type declaration creates one.

## How much extensibility do we need?

| Mechanism | What a library author can add | Cost to Finch |
| --- | --- | --- |
| Compiler synthesis for known traits | Another encoder, or a handwritten conformance | Define the standard trait contracts and a fixed expansion for each. |
| Restricted access to type structure at compile time | A new derivation, such as a schema generator that inspects a type without a value | Specify field access, generic types, privacy, diagnostics, and compile-time evaluation. |
| General macros or compiler plugins | Arbitrary declarations and transformations | Define an expansion language, execution model, and build dependencies. |

Use [JSON and a custom text format](encoding.md) as the first test.
A new format should require no compiler changes. A request to generate a
database schema from `Point` without a value would test a different
capability. Revisit exposing type structure if that becomes a goal.

## What a type author controls

**Decision.** Choose independently for `Encode` and `Debug`. For
each trait, request synthesis in the defining module, write an
ordinary `impl`, or leave the trait unimplemented. Both generated and
handwritten implementations satisfy the same bounds. A library calls
the trait method either way.

For a struct, synthesis visits every stored field in declaration order,
including module-private fields. It skips computed properties. The
`Point` example would encode as `{}` if it used public fields alone.
Changing visibility should leave the encoded representation intact.

### Redact the token and encode the user

A service wants to send the user's ID as `user_id` and leave the token
out of every response. Debug logs should show that a token exists
without printing its contents. Give the token a handwritten `Debug`
implementation and leave `Encode` unimplemented.

```finch
struct AccessToken {
    let raw: String
}

impl Debug for AccessToken {
    func debugDescription() -> String { "<redacted>" }
}

struct User: Debug {
    let userID: Int
    let token: AccessToken
}
```

The derived `Debug` implementation for `User` calls the token's
`debugDescription()`. A handwritten `Encode` implementation on `User`
can pass just the ID to any [encoder](encoding.md#the-standard-library-contract).

```finch
impl Encode for User {
    func encode<E: Encoder>(to encoder: E) -> Result<Void, EncodeError> {
        encoder.beginRecord("User")?
        encoder.field("user_id", value: self.userID)?
        return encoder.endRecord()
    }
}
```

Assume `Json` and `Tiny` are imported and the enclosing function
returns a compatible `Result`.

```finch
let user = User(userID: 7, token: AccessToken(raw: "example"))
let json = Json.encode(user)?
let tiny = Tiny.encode(user)?
print(json)
print(tiny)
print(user.debugDescription())
```

Expect three lines.

```text
{"user_id":7}
User{user_id=7;}
User(userID: 7, token: <redacted>)
```

The encoder receives one integer field. Only values passed to
`field` need `Encode`. Adding a stored field to `User` leaves the handwritten
output unchanged, but changes its derived debug text if the field
implements `Debug`. Storing the token as a plain `String` would lose
the protection of the wrapper.

- **Reject** `Json.encode(user.token)`. The wrapper has no `Encode`.
- **Reject** deriving `Encode` on `User` alongside its handwritten
  implementation. The [coherence rules](conformance.md) allow only
  one implementation per trait and type.
- Remove the handwritten implementation and change the declaration
  to `struct User: Encode, Debug`. **Reject** that version at
  `User.token`. Synthesis needs `AccessToken: Encode`
  because it would visit every stored field. Never silently omit a
  field whose type lacks a required trait.

### When endpoints need different fields

Use a separate [response struct](patterns-application.md#data-transfer-object)
when an endpoint has its own contract. Its field names supply the
keys. The caller chooses which value to encode.

```finch
struct UserResponse: Encode {
    let user_id: Int
}

impl User {
    func response() -> UserResponse {
        UserResponse(user_id: self.userID)
    }
}
```

For `user.response()`, [the two encoders](encoding.md#one-value-two-formats)
produce `{"user_id":7}` and `UserResponse{user_id=7;}`. Adding a
stored field to `UserResponse` changes both derived outputs. A
[custom implementation](encoding.md#customizing-a-single-type) can
use a key like `"user-id"` that cannot be a field name. Libraries
can handle uniform naming conventions for an entire format.

Start without field attributes or a second list of keys. The cost is
writing the mapping when just one field in a large record needs a
different name. See [the comparison](comparisons.md#serialization-without-public-reflection).

## Validating decoded values

Keep encoding, debugging and decoding independent.
Decoding bytes into an integer can succeed while constructing a
[`Port`](construction.md#build-a-complete-value) fails. Use the same
factory for a configuration file and a direct call. Assume a library
helper `Json.decodeInt` returning `Result<Int, JsonError>`.

```finch
enum ConfigError {
    case input(JsonError)
    case port(PortError)
}

func readPort(_ text: String) -> Result<Port, ConfigError> {
    let value = Json.decodeInt(text).mapError { reason in
        ConfigError.input(reason)
    }?
    return Port.parse(value).mapError { reason in
        ConfigError.port(reason)
    }
}
```

Expect `"443"` to succeed. Malformed input fails before the factory
runs. `"0"` reaches the factory and returns `.err(.port(.outOfRange))`.
An encoding conformance grants no permission to construct a value.
The factory is important even inside the defining module, where
`Port(value: 0)` would be accessible.

The [database example's `Decode`](sync.md#one-query-across-three-receivers)
belongs to that library.

## What must appear in the input?

**Decision.** A key may be omitted only when its field declares a
default. Use that default only for an absent key. Check every supplied
value against the field type. An optional accepts `null` and still
requires a key unless it has a [default](construction.md#build-a-complete-value).

The standard `Decode` trait uses the same synthesis request
as `Encode` and `Debug`. Here the expected result type tells the
proposed `Json.decode` function which record to construct.

```finch
struct SettingsInput: Decode {
    let port: Int
    let label: String?
    let retries: Int = 3
}

func configuredPort(_ text: String) -> Result<Port, ConfigError> {
    let input: SettingsInput = Json.decode(text).mapError { reason in
        ConfigError.input(reason)
    }?
    return Port.parse(input.port).mapError { reason in
        ConfigError.port(reason)
    }
}
```

| JSON input | Expected result for `SettingsInput` |
| --- | --- |
| `{"port":443,"label":null,"retries":2}` | `label` is `nil` and `retries` is 2 |
| `{"port":443,"label":null}` | `label` is `nil` and `retries` is 3 |
| `{"port":443,"retries":2}` | Missing `label` |
| `{"port":443,"label":"api","retries":null}` | Expected `Int` at `retries` |
| `{"port":443,"label":"api","retries":"2"}` | Expected `Int` at `retries` |

Change the declaration to `let label: String? = .some("guest")`.
Now an omitted `label` gives `.some("guest")` and an explicit `null`
still gives `nil`. Write `let label: String? = nil` to accept either
input as `nil`.

Adding `retries` with a default lets a new reader accept older
documents. Changing the default changes what those documents mean.
Review default changes alongside field names and types.

- Match names exactly after decoding JSON escapes. Order is irrelevant.
  Reject unknown and duplicate keys in each record. Check duplicates
  before a dictionary can discard them. A misspelled `retrise` must
  fail even if the record also supplies `retries`.
- Reject `"443"` for an integer port. Report the field path and reason
  in `JsonError`. Never supply a default for a malformed value. When
  encoding a record for this contract, write every key, including
  `null` for `nil`.
- Construct the complete input record before calling `Port.parse`.
  A valid record with port 0 reaches the factory and returns
  `.err(.port(.outOfRange))`. A missing required key fails before
  the factory runs.

### Which records can request decoding?

**Open proposal.** Generate `Decode` for a concrete struct only when
a caller with access to the type can construct it field by field.
Require a synthesized memberwise initializer, a visible argument for
every stored field and a `Decode` implementation for every field type.
Check visibility from outside the module for a public struct and
inside it for a module-private struct.

| Record | Proposed outcome | Reason |
| --- | --- | --- |
| `SettingsInput` above | Accept | Its module can supply every field. |
| Public [`Point`](construction.md#exporting-a-plain-record) with `pub let x` and `pub let y` | Accept | A client can call `Point(x:y:)`. |
| Public [`Port`](construction.md#build-a-complete-value) | Reject | A client cannot supply its private `value`. |
| Public [`Ticket`](construction.md#private-fields-and-explicit-initializers) | Reject | Its public initializer omits the private fields, even though they have defaults. |
| [`Interval`](construction.md#protecting-a-validated-value) | Reject | An explicit initializer suppressed memberwise construction. |

For example, adding a private revision to a public record should make
the compiler point out the change in what can be decoded.

```finch
pub struct Issue: Decode {
    pub let title: String
    var revision: Int = 0
}
```

**Reject** `Decode` at `Issue`. Point to `revision` and explain that
`Issue(title:)` has no `revision:` argument. Accepting the value would
let external input choose a private revision. Silently skipping it
would lose data on a round trip through synthesized `Encode`. Use a
separate input record or a handwritten `impl Decode`.

A named factory alone leaves memberwise construction available. Finch
cannot infer which factory to call or whether it enforces an invariant.
For [validated values](#validating-decoded-values), call the factory
explicitly. A nested record containing `Port` needs a real `Decode`
implementation on `Port`. Generating the outer decoder grants no access
to the inner representation.

### Can an immutable field have a fallback?

**Decision.** Use the same [default argument](construction.md#defaults-on-immutable-fields)
for ordinary construction and synthesized decoding. Adding `Decode`
to `RetrySettings` leaves the generated initializer and `copy` intact.

```finch
pub struct RetrySettings: Decode {
    pub let retries: Int = 3
}
```

| Input | Equivalent construction | Result of `copy()` |
| --- | --- | --- |
| `{}` | `RetrySettings()` | 3 retries |
| `{"retries":5}` | `RetrySettings(retries: 5)` | 5 retries |

A supplied `null` fails because `Int` cannot hold it. Choosing a
default after that error would hide invalid input. When the key is
absent, use 3. When present and valid, initialize `retries` once with
the decoded value. See the [Swift and Kotlin examples](comparisons.md#decoding-and-construction).

### Evolving a record

A strict client will reject a new field added by a server. For a
versioned format, use a separate input record for each version or
write `impl Decode` to handle the differences explicitly. A partial
update may need three outcomes for one field (leave it alone, clear
it, or set it). A [handwritten decoder](decoding.md#one-lookup-for-a-partial-update)
can read `Field<String?>` once to distinguish all three.
See the [comparison with Swift, Kotlin and Serde](comparisons.md#missing-and-null-fields).

## Compiler boundary

After collecting declarations and resolving field types, insert the
requested implementations before coherence checking. Use canonical trait
identities so a user-defined trait named `Debug` cannot trigger synthesis.
Check generated bodies with the usual visibility, type, ownership, and
isolation rules. Preserve source locations and offer an expansion dump.
Lower through normal [MIR](mir.md).

Start with concrete structs and enums. For a future `Page<T>` containing
`[T]`, derive the bounds needed to encode the array using conditional
conformance. Report a missing implementation at the offending field and
point to the trait in the declaration list. Track dependencies on
names, order, cases, field types, selected implementations, and the
compiler's synthesis rules. For decoding, also track defaults,
field visibility and the availability of memberwise construction.
Rebuild affected bodies after a rename even if the layout is identical.

**Tests.** Compare generated and handwritten output for a record and
an enum with payloads. Feed one implementation to two encoders. Fail a
write midway and verify that later fields are skipped. Reject duplicate
implementations and missing field conformances. Change a field name and
inspect rebuilt output. Check that a validated decoder rejects bad input.
