# Codecs (`Json` & `Tiny`)

```finch
import Json
import Tiny
import codec
```

Finch separates **format-independent serialization traits** (`Encode`, `Decode`, `Encoder`, `Decoder`, `RecordDecoder`) from **concrete format libraries** (`Json`, `Tiny`, or user-defined formats). Structs and enums opt into compiler synthesis with `: Encode, Decode, Debug`—without macros, annotations, or runtime reflection.

> **Guide:** See [JSON Codecs and Importing Rust Crates](../json-and-rust-interop.md) for practical strict JSON decoding and encoding walkthroughs.

---

## Compiler Synthesis (`: Encode, Decode, Debug`)

```finch
pub struct ServerConfig: Equatable, Debug, Encode, Decode {
    pub let host: String
    pub let port: Int = 8080
    pub let debugMode: Bool = false
}
```

### Synthesis & Decoding Rules

1. **All stored fields**: Synthesized `Encode`, `Decode`, and `Debug` include every stored field in declaration order.
2. **Omission requires a default**: A missing key in encoded input is accepted **only** if the corresponding field has a declared default value; otherwise decoding fails with `.missingKey(name)`.
3. **Explicit `null`**: Explicit `null` requires an `Optional<T>` (`T?`) field and decodes to `nil`. Passing `null` to a non-optional field fails with `.invalidValue`.
4. **Strict validation**: Unknown keys (`.unknownKey`), duplicate keys including escaped duplicates such as `\u0061` (`.duplicateKey`), invalid values (`.invalidValue`), and trailing non-whitespace bytes are **always rejected**.
5. **Nested optionals (`T??`)**: Encoding or decoding `T??` in formats that cannot distinguish `null` from absent rejects ambiguity with `.ambiguousNull`. Use [`Field<T?>`](#fieldt) for partial update patches instead.
6. **Custom overrides**: Omit `Encode` or `Decode` from the type header and write `impl Encode for T` or `impl Decode for T` manually to preserve factory validation or custom wire formats.

---

## Codec Traits

### `Encode` and `Decode`

```finch
pub trait Encode {
    func encode<E: Encoder>(to encoder: E) -> Result<Void, EncodeError>
}

pub trait Decode {
    static func decode<D: Decoder>(from decoder: D) -> Result<Self, DecodeError>
}
```

- **Standard conformances**: `Bool`, all integer types, `Float64`, `String`, `Optional<T>` (when `T` conforms), `[T]` (when `T` conforms), and `[String: V]` (when `V` conforms).
- **Generic decoding**: Because `decode(from:)` is a `static` trait method, invoke it via a named generic parameter (`T.decode(from: decoder)?`), never through `any Decode`.

### `Encoder`

```finch
pub trait Encoder {
    func beginRecord(_ name: String) -> Result<Void, EncodeError>
    func field<T: Encode>(_ name: String, value: T) -> Result<Void, EncodeError>
    func endRecord() -> Result<Void, EncodeError>
    func integer(_ value: Int) -> Result<Void, EncodeError>
    func string(_ value: String) -> Result<Void, EncodeError>    // default provided
    func boolean(_ value: Bool) -> Result<Void, EncodeError>     // default provided
    func null() -> Result<Void, EncodeError>                     // default provided
}
```

### `Decoder` and `RecordDecoder`

```finch
pub trait Decoder {
    associatedtype Record: RecordDecoder
    func record(_ name: String) -> Result<Record, DecodeError>
    func integer() -> Result<Int, DecodeError>
    func string() -> Result<String, DecodeError>
    func boolean() -> Result<Bool, DecodeError>                  // default provided
    func optional<T: Decode>() -> Result<T?, DecodeError>
}

pub trait RecordDecoder {
    func field<T: Decode>(_ name: String) -> Result<Field<T>, DecodeError>
    func required<T: Decode>(_ name: String) -> Result<T, DecodeError>  // default provided
}
```

---

## `Field<T>`

```finch
pub enum Field<T> {
    case missing
    case present(T)
}
```

Returned by `RecordDecoder.field(_:)` so handwritten decoders distinguish **omitted keys** (`.missing`) from **explicitly present keys** (`.present(value)`), including explicit `null` for `Field<T?>`:

- `.missing` — key omitted from payload (leave existing value unchanged).
- `.present(nil)` — key present with explicit `null` (clear the field).
- `.present(.some(v))` — key present with value `v` (update the field).

```finch
pub struct ProfilePatch {
    pub let displayName: Field<String>
    pub let bio: Field<String?>
}

impl Decode for ProfilePatch {
    static func decode<D: Decoder>(from decoder: D) -> Result<ProfilePatch, DecodeError> {
        let rec = decoder.record("ProfilePatch")?
        let displayName: Field<String> = rec.field("displayName")?
        let bio: Field<String?> = rec.field("bio")?
        return .ok(ProfilePatch(displayName: displayName, bio: bio))
    }
}
```

---

## Error Types

### `EncodeError`

```finch
pub enum EncodeError {
    case failed(String)
    case ambiguousNull
    case unsupportedName(String)
}
```

### `DecodeError`

```finch
pub enum DecodeError {
    case missingKey(String)
    case unknownKey(String)
    case duplicateKey(String)
    case invalidValue(String)
}
```

### `JsonError`

```finch
pub enum JsonError {
    case invalidSyntax(String)
    case missingKey(String)
    case unknownKey(String)
    case duplicateKey(String)
    case invalidValue(String)
    case ambiguousNull
}
```

All three error enums are derived `Send`.

---

## `Json` Module

```finch
import Json
```

| Function | Signature | Description |
| :--- | :--- | :--- |
| `Json.encode` | `pub func encode<T: Encode>(_ value: T) -> Result<String, JsonError>` | Serializes `value` into strict UTF-8 JSON text. |
| `Json.decode` | `pub func decode<T: Decode>(_ text: String) -> Result<T, JsonError>` | Strictly decodes `text` into `T`, rejecting unknown keys, duplicate keys (including `\uXXXX`-escaped duplicates), invalid types, and trailing tokens. |
| `Json.decodeInt` | `pub func decodeInt(_ text: String) -> Result<Int, JsonError>` | Strictly decodes a standalone JSON integer literal. |
| `Json.quote` | `pub func quote(_ text: String) -> String` | Escapes and wraps `text` as a valid JSON string literal (`"..."`). |

```finch
import Json

struct Event: Equatable, Encode, Decode {
    let id: Int
    let kind: String
    let retries: Int = 3
}

# func demo() -> Result<String, JsonError> {
let raw = #"{"id":7,"kind":"deploy"}"#
let event: Event = Json.decode(raw)?
assert(event.id == 7 && event.retries == 3)
let out = Json.encode(event)?
# return .ok(out)
# }
```

---

## `Tiny` Module

```finch
import Tiny
```

`Tiny` is a compact structured text format (`RecordName{field=value;}`) that validates record and field names (rejecting spaces, hyphens, or empty names with `.unsupportedName`).

| Function | Signature | Description |
| :--- | :--- | :--- |
| `Tiny.encode` | `pub func encode<T: Encode>(_ value: T) -> Result<String, EncodeError>` | Encodes `value` into `Tiny` text format. |
| `Tiny.decode` | `pub func decode<T: Decode>(_ text: String) -> Result<T, DecodeError>` | Decodes `Tiny` text into `T`. |

---

## Validated Wrapper Pattern

To enforce domain invariants on decode without weakening type safety, wrap a primitive in a one-field `struct` with a private field, a validating factory, and a custom `Decode` implementation:

```finch
pub struct ValidPort: Equatable, Debug {
    let raw: Int
}

impl ValidPort {
    pub static func parse(_ value: Int) -> Result<ValidPort, DecodeError> {
        if value < 1 || value > 65535 {
            return .err(.invalidValue("port must be in 1...65535"))
        }
        return .ok(ValidPort(raw: value))
    }

    pub func value() -> Int {
        self.raw
    }
}

impl Decode for ValidPort {
    static func decode<D: Decoder>(from decoder: D) -> Result<ValidPort, DecodeError> {
        let n = decoder.integer()?
        return ValidPort.parse(n)
    }
}
```

---

## Round-Trip & Patch Helpers (`import codec`)

```finch
import codec
```

The `codec` module provides round-trip helpers, patch application, error predicates, and reference `Encoder`/`Decoder` writers:

```finch
pub enum TinyRoundTripError {
    case encode(EncodeError)
    case decode(DecodeError)
}

pub enum CodecValue {
    case null
    case boolean(Bool)
    case integer(Int)
    case string(String)
    case record([String: CodecValue])
}
```

| Function | Signature | Description |
| :--- | :--- | :--- |
| `roundTripJson` | `pub func roundTripJson<T: Encode & Decode>(_ value: T) -> Result<T, JsonError>` | Encodes `value` with `Json.encode` and immediately decodes it back with `Json.decode`. |
| `roundTripTiny` | `pub func roundTripTiny<T: Encode & Decode>(_ value: T) -> Result<T, TinyRoundTripError>` | Encodes `value` with `Tiny.encode` and decodes it back with `Tiny.decode`. |
| `applyField` | `pub func applyField<T>(_ current: T, _ patch: Field<T>) -> T` | Returns `current` for `.missing` and `next` for `.present(next)`. |
| `isMissingKeyError` | `pub func isMissingKeyError(_ error: JsonError) -> Bool` | `true` when `error` is `.missingKey(_)`. |
| `isUnknownKeyError` | `pub func isUnknownKeyError(_ error: JsonError) -> Bool` | `true` when `error` is `.unknownKey(_)`. |
| `encodeWithTinyWriter` | `pub func encodeWithTinyWriter<T: Encode>(_ value: T) -> Result<String, EncodeError>` | Encodes `value` using the `codec` module's reference `Encoder` for `Tiny`. |
| `encodeWithJsonWriter` | `pub func encodeWithJsonWriter<T: Encode>(_ value: T) -> Result<String, EncodeError>` | Encodes `value` using the `codec` module's reference `Encoder` for JSON. |
