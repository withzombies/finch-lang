# Writing an encoder library

**API sketch.** The type author describes a value once through `Encode`.
A library implements `Encoder` to choose the representation. A caller
selects the format with an ordinary import and function call.

## One value, two formats

```finch
import Json
import Tiny

struct Point: Encode {
    let x: Int
    let y: Int
}

func show(_ point: Point) -> Result<Void, EncodeError> {
    let json = Json.encode(point)?
    let tiny = Tiny.encode(point)?
    print(json)
    print(tiny)
    return .ok(())
}
```

Passing `Point(x: 3, y: 4)` prints two lines.

```text
{"x":3,"y":4}
Point{x=3;y=4;}
```

The sample `Tiny` package implements a deliberately small text format.
The application can add that dependency without editing `Point`.
Both functions return strings here. A binary package could return
`Result<[UInt8], EncodeError>` using the same input trait.

## The standard library contract

Implemented on macOS arm64 for records, integers, strings, booleans, and
optionals. `beginRecord(_:)`, `field(_:value:)`, `endRecord()`, and
`integer(_:)` are required on every `Encoder`; `string(_:)`, `boolean(_:)`,
and `null()` carry default bodies so a minimal record-and-integer format
can omit them while full formats such as `Json` and `Tiny` override all
seven.

```finch
pub trait Encode {
    func encode<E: Encoder>(to encoder: E) -> Result<Void, EncodeError>
}

pub trait Encoder {
    func beginRecord(_ name: String) -> Result<Void, EncodeError>
    func field<T: Encode>(_ name: String, value: T) -> Result<Void, EncodeError>
    func endRecord() -> Result<Void, EncodeError>
    func integer(_ value: Int) -> Result<Void, EncodeError>

    func string(_ value: String) -> Result<Void, EncodeError> { ... }
    func boolean(_ value: Bool) -> Result<Void, EncodeError> { ... }
    func null() -> Result<Void, EncodeError> { ... }
}

impl Encode for Int {
    func encode<E: Encoder>(to encoder: E) -> Result<Void, EncodeError> {
        encoder.integer(self)
    }
}
```

Standard library `Encode` conformances are implemented for `Int`, `String`,
`Bool`, and `Optional<T>` (encoding `.none` via `encoder.null()` and
`.some(v)` via `v.encode(to:)`). The standard library also reserves
well-known enum variant hook identities (`beginEnum` and `endEnum`) for
ABI stability; full enum payload encoding remains an open extension.

The [generated implementation for Point](reflection.md#start-with-compiler-synthesis)
calls `beginRecord`, `field` twice, then `endRecord`. Each field invokes
its value's `encode(to:)` with the same encoder. The standard library's
primitive conformances end that recursion at `integer`, `string`, `boolean`,
or `null`. A nested record starts a new `beginRecord`/`endRecord` pair.
All calls use named generic parameters, so implementations are specialized
for the concrete format and field types.

```finch
import Json
import Tiny

struct Status: Encode {
    let code: Int
    let ok: Bool
    let note: String?
}

let live = Status(code: 200, ok: true, note: nil)
// Json.encode(live) -> .ok("{\"code\":200,\"ok\":true,\"note\":null}")
// Tiny.encode(live) -> .ok("Status{code=200;ok=true;note=null;}")
```

**Reject** an `impl Encoder for BadWriter` that omits a required method
such as `integer(_:)` (compile-time diagnostic: missing required method
`integer(_:)`). Also **reject** deriving `Encode` on a struct containing a
field whose type does not conform to `Encode`.

## What the JSON library writes

`Json.encode` creates a fresh task-local writer, calls
`value.encode(to: writer)?`, then returns `Result<String, JsonError>`
(mapping `EncodeError` cases such as `.ambiguousNull`). Its
writer keeps one first-field flag per open object. A field writes a
comma only after an earlier field in the same object. Quote and escape
each key and string value per RFC 8259, then write a colon and encode its
value. Integers use decimal digits, booleans write `true` or `false`, and
`null()` writes `null`. This JSON representation omits the Finch type name.

| Call from the value | JSON appended | Tiny appended |
| --- | --- | --- |
| `beginRecord("Point")` | `{` | `Point{` |
| `field("x", value: 3)` including the integer | `"x":3` | `x=3;` |
| `field("y", value: 4)` including the integer | `,"y":4` | `y=4;` |
| `string("Ada")` / `boolean(true)` / `null()` | `"Ada"` / `true` / `null` | `"Ada"` / `true` / `null` |
| `endRecord()` | `}` | `}` |

## What the Tiny library author writes

Only the entry function is public. Assume private helpers
`validName(_ name: String) -> Bool` for ASCII identifiers and
`decimal(_ value: Int) -> String` for signed base-ten integers.
Assume `EncodeError` has an `unsupportedName(String)` case.

```finch
// Tiny/encode.finch
pub func encode<T: Encode>(_ value: T) -> Result<String, EncodeError> {
    let writer = Writer(text: "")
    value.encode(to: writer)?
    return .ok(writer.text)
}

class Writer {
    var text: String
}

impl Encoder for Writer {
    func beginRecord(_ name: String) -> Result<Void, EncodeError> {
        if !validName(name) { return .err(.unsupportedName(name)) }
        self.text = self.text + name + "{"
        return .ok(())
    }

    func field<T: Encode>(_ name: String, value: T)
        -> Result<Void, EncodeError> {
        if !validName(name) { return .err(.unsupportedName(name)) }
        self.text = self.text + name + "="
        value.encode(to: self)?
        self.text = self.text + ";"
        return .ok(())
    }

    func endRecord() -> Result<Void, EncodeError> {
        self.text = self.text + "}"
        return .ok(())
    }

    func integer(_ value: Int) -> Result<Void, EncodeError> {
        self.text = self.text + decimal(value)
        return .ok(())
    }
}
```

The recursive call in `field` handles both primitives and nested records.
For a record `Dot` with field `position` containing the example point,
expect `Dot{position=Point{x=3;y=4;};}`. The library never imports
`Point` or `Dot`. String concatenation keeps this example small.
Measure a growing output buffer for the implementation.

If a nested field fails, `?` returns the same error through each layer.
The private writer is dropped and no partial string reaches the caller.
A streaming encoder must document what happens to bytes already written.
A format that cannot represent a value must report an error.

## Customizing a single type

A type author can write an implementation directly. For example, encode a
validated [Port](construction.md) as its integer in every format.

```finch
impl Encode for Port {
    func encode<E: Encoder>(to encoder: E) -> Result<Void, EncodeError> {
        self.value.encode(to: encoder)
    }
}
```

A handwritten [`Encode` for `User`](reflection.md#redact-the-token-and-encode-the-user)
can omit the token and rename the ID while keeping derived `Debug`.
An endpoint that needs a different key can use [`UserResponse`](reflection.md#when-endpoints-need-different-fields).
Remove `Encode` from the declaration of `UserResponse` before adding
this implementation.

```finch
impl Encode for UserResponse {
    func encode<E: Encoder>(to encoder: E) -> Result<Void, EncodeError> {
        encoder.beginRecord("UserResponse")?
        encoder.field("user-id", value: self.user_id)?
        return encoder.endRecord()
    }
}
```

JSON produces `{"user-id":7}`. Tiny returns `.err(.unsupportedName("user-id"))`
because its identifiers exclude hyphens. Rewriting the key silently
would change the contract. A naming convention such as snake case can
live in the encoder library. If two distinct keys map to the same
output name, the library should report the collision.

For a representation specific to one endpoint or format, use a local
[wrapper struct](conformance.md#a-foreign-trait-and-a-foreign-type)
with its own implementation. This works even when the trait and the
original type both belong to dependencies.
A second implementation for the same pair would violate coherence.

For the reverse direction, see [decoding a validated port](decoding.md#validating-a-port)
with the same two formats.

## Nested optionals in JSON

When the encoder supports optionals, keep the ordinary JSON spelling
for values that [decode back to the original](decoding.md#what-the-format-library-supplies).
For this proposed API, assume an `EncodeError.ambiguousNull` case.

```finch
import Json

let absent: String?? = .none
let cleared: String?? = .some(nil)
let named: String?? = .some(.some("Ada"))
let a = Json.encode(absent)
let b = Json.encode(cleared)
let c = Json.encode(named)
```

Expect `a` to contain the JSON text `null` and `c` to contain the
quoted JSON string `"Ada"`. **Reject** encoding `cleared` at runtime
with `.err(.ambiguousNull)`. Decoding `null` would give `.none` and
lose the outer `.some`. All three values are valid Finch values.

At any depth, reject a present optional whose payload would encode
as bare `null`. Apply the check to the payload itself. An object with
a nullable field still encodes as an object. Never silently omit an
ambiguous field. Use an explicit tagged wrapper to preserve all states.

## Beyond the experiment

Records, integers, RFC 8259 escaped strings, booleans, and optionals
(including nested-optional `.ambiguousNull` rejection) are implemented and
tested in `Json` and `Tiny` on macOS arm64. Before stabilizing `Encoder`
completely, finalize the reserved enum variant hooks (`beginEnum` /
`endEnum`), sequences, maps, and binary formats that require lengths up
front or stable field numbers. A format that needs information absent from
the contract may need an explicit adapter.

**Acceptance tests.** Encode an empty record, a nested record followed by
another field, and a negative integer with both libraries. Fail inside
a nested field and verify no later field is visited. Reject a derived
encoding when a field lacks `Encode`. Accept a handwritten
implementation that omits that field. Add `Tiny` without changing the
compiler, standard library, or the original model.
