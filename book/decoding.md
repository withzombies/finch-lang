# Writing a decoder by hand

**Decision.** Use the standard library enum `Field<T>` to represent
key presence. The payload type `T` determines whether null is legal.
Implement `Decode` with a [static trait method](traits.md#static-trait-methods)
that constructs a value of the conforming type.

## One lookup for a partial update

A profile update can leave a name alone, clear it or replace it.
Use `Field<String?>` for the update and `String?` for the stored name.

```finch
pub enum Field<T> {
    case missing
    case present(T)
}

struct Profile {
    let name: String?
}

struct ProfilePatch {
    let name: Field<String?>
}

impl Decode for ProfilePatch {
    static func decode<D: Decoder>(from decoder: D)
        -> Result<ProfilePatch, DecodeError> {
        let record = decoder.record("ProfilePatch")?
        let name: Field<String?> = record.field("name")?
        return .ok(ProfilePatch(name: name))
    }
}

impl ProfilePatch {
    func apply(to profile: Profile) -> Profile {
        return match self.name {
            case .missing => profile
            case let .present(name) => profile.copy(name: name)
        }
    }
}
```

The caller gives `Json.decode` the desired type through the local
binding. The presence check stays inside the patch.

```finch
func update(_ profile: Profile, from text: String)
    -> Result<Profile, JsonError> {
    let patch: ProfilePatch = Json.decode(text)?
    return .ok(patch.apply(to: profile))
}
```

Start each row with `Profile(name: .some("Sam"))`. A present value
has exactly the type accepted by `copy(name:)`, including `nil`.

| JSON | Result of the lookup | Name after applying the patch |
| --- | --- | --- |
| `{}` | `.ok(.missing)` | `"Sam"` |
| `{"name":null}` | `.ok(.present(nil))` | `nil` |
| `{"name":"Rae"}` | `.ok(.present(.some("Rae")))` | `"Rae"` |
| `{"name":7}` | Type error at `name` | No patch produced |

Change the lookup type to `Field<String>` and `null` is a type error.
Omission still returns `.missing`. A field decoder runs only for a
present key, so the containing record handles omission. A standalone
`String` decoder never has to understand missing keys.

## Three ways to expose presence

| Choice | How to read the patch | Cost |
| --- | --- | --- |
| A. Check first | Call `record.contains("name")`, then read a `String?` when present. | Two calls repeat the key. Omitting the check can lose the distinction. |
| B. Return `Field<T>` | Read `Field<String?>` once and match `.missing` or `.present(name)`. | An explicit three-way match needs a nested optional pattern. |
| C. Return three cases | Read `Field<String>` with `.missing`, `.null` and `.value(name)`. | Even an integer field that cannot accept `null` has a null case to handle. |

**Decision.** Use B. Code that needs to distinguish all three
states can match `.missing`, `.present(.none)` and
`case let .present(.some(name))`. The common update above only needs
two arms. [Swift and Rust examples](comparisons.md#detecting-a-missing-key)
show the same distinction using a separate check or nested optionals.

## What the format library supplies

The [encoder](encoding.md#the-standard-library-contract) starts with
a value. The static `Decode.decode(from:)` method constructs one.
Implemented on macOS arm64 for records, integers, strings, booleans, and
optionals (`boolean()` carries a default body on `Decoder`, while
`record(_:)`, `integer()`, `string()`, and `optional<T: Decode>()` are
required).

```finch
pub trait Decode {
    static func decode<D: Decoder>(from decoder: D) -> Result<Self, DecodeError>
}

pub trait Decoder {
    associatedtype Record: RecordDecoder

    func record(_ name: String) -> Result<Record, DecodeError>
    func integer() -> Result<Int, DecodeError>
    func string() -> Result<String, DecodeError>
    func boolean() -> Result<Bool, DecodeError> { ... }
    func optional<T: Decode>() -> Result<T?, DecodeError>
}

pub trait RecordDecoder {
    func field<T: Decode>(_ name: String) -> Result<Field<T>, DecodeError>

    func required<T: Decode>(_ name: String) -> Result<T, DecodeError> {
        let field: Field<T> = self.field(name)?
        return match field {
            case .missing => .err(.missingKey(name))
            case let .present(value) => .ok(value)
        }
    }
}
```

The standard implementations for `Int`, `String`, and `Bool` call the
matching primitive. `Optional<T>` calls `optional()`, which returns
`.ok(nil)` for explicit null and otherwise decodes `T` and wraps success in
`.some`. A format that cannot represent null never takes that branch.
A JSON reader ignores the record name. [Tiny](encoding.md#one-value-two-formats)
checks it against the name preceding the opening brace.

**Reject** an `impl Decoder` that omits a required method such as
`optional()` (compile-time diagnostic: missing required method
`optional()`).

For `String??`, JSON `null` gives `.none` and `"Ada"` gives
`.some(.some("Ada"))`. Neither represents `.some(nil)`, so the
[JSON encoder rejects that value](encoding.md#nested-optionals-in-json).
An omitted field still follows the record's default rules.

For [`SettingsInput`](reflection.md#what-must-appear-in-the-input),
generated code can read the fields this way inside `decode(from:)`.

```finch
let record = decoder.record("SettingsInput")?
let port: Int = record.required("port")?
let label: String? = record.required("label")?
let retries: Field<Int> = record.field("retries")?
return match retries {
    case .missing => .ok(SettingsInput(port: port, label: label))
    case let .present(n) =>
        .ok(SettingsInput(port: port, label: label, retries: n))
}
```

The constructor supplies the default. With many defaults, lower one
choice per field before constructing the record once. Avoid generating
a separate constructor call for every combination of absent fields.

## Validating a port

```finch
impl Decode for Port {
    static func decode<D: Decoder>(from decoder: D)
        -> Result<Port, DecodeError> {
        let value = decoder.integer()?
        return Port.parse(value).mapError { _ in
            DecodeError.invalidValue("Port")
        }
    }
}
```

Both JSON and Tiny can reuse this implementation. An integer outside
the allowed range reaches [`Port.parse`](construction.md#build-a-complete-value)
once. A string fails before the call. The mapping loses the specific
`PortError`. Use [a separate input record](reflection.md#what-must-appear-in-the-input)
when the caller needs to handle that error separately.

A generic format reader with `T: Decode` calls `T.decode(from: reader)`.
**Reject** an instance method in place of the static requirement.
There is no instance yet. **Reject**
`let x = Json.decode(text)?` when nothing fixes the result type.
A call through `any Decode` has the same problem. The caller needs
a concrete type or a named generic parameter.

## Who checks the rest of the record?

**Decision.** Implemented on macOS arm64. Both `Json.decode` (strict RFC
8259) and `Tiny.decode` parse the complete input into an arena-backed
document before invoking `T.decode(from:)`, enforcing four strictness
guarantees uniformly for synthesized and handwritten decoders:

1. **Trailing-byte rejection**: any non-whitespace byte after the root
   value fails parsing with `.invalidSyntax`.
2. **Duplicate-key rejection after unescaping**: JSON object keys are
   unescaped—including `\uXXXX` escapes and UTF-16 surrogate pairs—before
   indexing, so escaped collisions fail before lookup with `.duplicateKey`.
3. **Arena-backed visited-key tracking**: each opened `RecordDecoder`
   records every key queried via `field(_:)` or `required(_:)` inside the
   shared document arena.
4. **Post-return unknown-key check and cleanup**: after `T.decode(from:)`
   returns `.ok(value)`, the format driver inspects every opened record in
   insertion order and rejects the first unvisited key with `.unknownKey`
   (even when a handwritten method returned `.ok` early), then frees the
   root handle and every child arena handle. If `T.decode(from:)` already
   returned `.err`, that first failure is preserved and mapped to
   `JsonError` or `DecodeError`.

```finch
import Json

struct SettingsInput: Decode, Equatable {
    let port: Int
    let label: String?
    let retries: Int = 3
}

let ok: Result<SettingsInput, JsonError> =
    Json.decode("{\"port\":8080,\"label\":null}")
let missing: Result<SettingsInput, JsonError> =
    Json.decode("{\"port\":8080}")
let unknown: Result<SettingsInput, JsonError> =
    Json.decode("{\"port\":8080,\"label\":\"ok\",\"extra\":1}")
let dup: Result<SettingsInput, JsonError> =
    Json.decode("{\"port\":8080,\"p\\u006frt\":9090,\"label\":null}")
let trailing: Result<SettingsInput, JsonError> =
    Json.decode("{\"port\":8080,\"label\":null} trailing")
```

Expect `ok` to be `.ok(SettingsInput(port: 8080, label: nil, retries: 3))`.
**Reject** at runtime:
- `missing` returns `.err(.missingKey("label"))` because `label` has no
  declared default.
- `unknown` returns `.err(.unknownKey("extra"))` after `decode(from:)`
  returns because `"extra"` was never visited on the opened record.
- `dup` returns `.err(.duplicateKey("port"))` because `"p\u006frt"`
  unescapes to `"port"`.
- `trailing` returns `.err(.invalidSyntax(...))` because non-whitespace
  bytes follow the root JSON object.

Similarly, `{"name":"Rae","admin":1}` fails at `"admin"` when decoded as
`ProfilePatch`: a misspelled field cannot turn into a successful empty
patch.

Measuring nested objects and wide records before designing a zero-copy
streaming interface remains an open performance experiment. Testing a
retained record handle after return—invalidating every alias when the
reader closes—remains part of the lifecycle hardening suite.
