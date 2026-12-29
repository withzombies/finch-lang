# Codecs & Data Formats (`json`, `toml`, `asn1`, `encoding` & `codec`)

[API reference](../api/index.md) · [`json`](../api/json.md) · [`codec`](../api/codec.md) · [`toml`](../api/toml.md) · [`encoding`](../api/encoding.md) · [`asn1`](../api/asn1.md) · [`prelude`](../api/prelude.md)

Ask Finch to generate both sides of a JSON conversion, then check that
decoding restores the original value.

```finch
import codec

struct Reading: Encode, Decode, Equatable {
    let station: String
    let degrees: Int
}

func main() {
    let reading = Reading(station: "North", degrees: -3)
    precondition(codec.roundTripJson(reading) == .ok(reading))
}
```

Finch separates **format-independent serialization traits** (`Encode`, `Decode`, `Encoder`, `Decoder`, `RecordDecoder`, `ListDecoder`) from **concrete format libraries** (`json`, `toml`, or [a format of your own](#write-a-format)). Structs and enums opt into compiler synthesis with `: Encode, Decode, Debug`—without macros, annotations, or runtime reflection.

> **Guide:** See [JSON codecs](../json-and-rust-interop.md) for practical strict JSON decoding and encoding walkthroughs.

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

A [synthesized enum](../json-and-rust-interop.md#enum-cases-on-the-wire)
writes the name under `"case"`. Only cases with payloads include `"data"`.
For example, `case active(Int)` gives `{"case":"active","data":{"_0":7}}`.
With `case active(id: Int)` the inner key is `"id"`. Every payload key
is required, even when its value can be `null`.

1. **All stored fields**: Synthesized `Encode`, `Decode`, and `Debug` include every stored field in declaration order.
2. **Omission requires a default**: A missing key in encoded input is accepted **only** if the corresponding field has a declared default value; otherwise decoding fails with `.missingKey(name)`.
3. **Explicit `null`**: Explicit `null` requires an `Optional<T>` (`T?`) field and decodes to `nil`. Passing `null` to a non-optional field fails with `.invalidValue`.
4. **Strict validation** rejects unknown keys (`.unknownKey`) by default. You can [ignore unknown keys](../json-and-rust-interop.md#reading-part-of-an-api-response). Both modes reject duplicate keys including escaped duplicates such as `\u0061` (`.duplicateKey`), invalid values (`.invalidValue`), and trailing non-whitespace bytes.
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
    static func visitFields<V: FieldVisitor>(_ visitor: V) -> Bool   // default provided
}
```

- **Standard conformances**: `Bool`, all integer types, `Float64`, `String`, `Optional<T>` (when `T` conforms), `[T]` and `Set<T>` (when `T` conforms), and `[String: V]` (when `V` conforms). In `collections`, `OrderedDict<String, V>`, `OrderedSet<T>` and `Deque<T>`. A dictionary with other keys has no encoding.
- **Generic decoding**: Because `decode(from:)` is a `static` trait method, invoke it via a named generic parameter (`T.decode(from: decoder)?`), never through `any Decode`.

### Ask a type for its fields

A library that maps a struct to a table, a form or a schema needs the names
of its fields before there is a value. `visitFields` calls a `FieldVisitor`
once for each field that `decode` reads, in the order of the declaration:

```finch
pub trait FieldVisitor {
    func field<T: Decode>(_ name: String, hasDefault: Bool)
}
```

```finch
struct Nest: Decode { let place: String; let height: Float64 }

struct Bird: Decode {
    let name: String
    let nest: Nest
    let age: Int = 0
}

/// `nest.place` for a field inside a field.
class Columns {
    let prefix: String
    var names: [String] = []
}

impl FieldVisitor for Columns {
    func field<T: Decode>(_ name: String, hasDefault: Bool) {
        let inner = Columns(prefix: f"{self.prefix}{name}.")
        if T.visitFields(inner) {
            self.names = self.names.appending(contentsOf: inner.names)
        } else {
            self.names = self.names.appending(f"{self.prefix}{name}")
        }
    }
}

func main() {
    let columns = Columns(prefix: "")
    precondition(Bird.visitFields(columns))
    precondition(columns.names == ["name", "nest.place", "nest.height", "age"])
}
```

- The result is `true` for a struct with a synthesized `decode`. **`false`
  means that the type has no list to give**: a number, a text, an array, an
  optional, an enum, or a type whose `decode` is written by hand. The visitor
  is not called then.
- `hasDefault` says whether the input may leave the field out. An optional
  field without `= nil` has no default.
- No value is made and no default is evaluated.
- A struct can contain itself, as in `let young: [Bird]`. A visitor that also
  follows the elements has to decide how deep it goes.

**A handwritten `decode` can tell its fields** if it writes `visitFields` as
well. The compiler cannot check that the two agree:

```finch
struct Period {
    let first: Int
    let last: Int
}

impl Decode for Period {
    static func decode<D: Decoder>(from decoder: D) -> Result<Period, DecodeError> {
        let record = decoder.record("Period")?
        return .ok(Period(first: record.required("first")?, last: record.required("last")?))
    }

    static func visitFields<V: FieldVisitor>(_ visitor: V) -> Bool {
        visitor.field<Int>("first", hasDefault: false)
        visitor.field<Int>("last", hasDefault: false)
        return true
    }
}
```

**Reject** a field whose type cannot be decoded, and a type that is not
`Decode`:

```finch,compile_fail
struct Secret { let text: String }

class Names { var count: Int = 0 }

impl FieldVisitor for Names {
    func field<T: Decode>(_ name: String, hasDefault: Bool) { self.count = self.count + 1 }
}

func main() {
    let names = Names()
    names.field<Secret>("text", hasDefault: false)   // `Secret` does not conform to `Decode`
    let _ = Secret.visitFields(names)                 // `Secret` has no `visitFields`
}
```

### `Encoder`

```finch
pub trait Encoder {
    func beginRecord(_ name: String) -> Result<Void, EncodeError>
    func field<T: Encode>(_ name: String, value: T) -> Result<Void, EncodeError>
    func endRecord() -> Result<Void, EncodeError>
    func beginList(count: Int) -> Result<Void, EncodeError>
    func item<T: Encode>(_ value: T) -> Result<Void, EncodeError>
    func endList() -> Result<Void, EncodeError>
    func integer(_ value: Int) -> Result<Void, EncodeError>
    func string(_ value: String) -> Result<Void, EncodeError>
    func boolean(_ value: Bool) -> Result<Void, EncodeError>
    func float(_ value: Float64) -> Result<Void, EncodeError>
    func null() -> Result<Void, EncodeError>
}
```

An array is a list: `beginList(count:)`, one `item(_:)` for each item, and
`endList()`. A set is a list too. A dictionary is a record named `Dictionary`
whose fields are its keys. So a format that has the methods above can carry
every type that `json` can.

A list tells its `count` first, because formats such as MessagePack and
PostgreSQL arrays write it before the items. A format that does not need it
ignores it. A record tells no count, since a handwritten `encode` may leave
fields out. A format that needs one keeps the fields until `endRecord()`.

An encoder implements every method. For a value that your format cannot
hold, return `.err(.failed(...))` and say so there. The record or list around
it then fails too, because `?` passes the error on.

```finch,compile_fail
struct IncompleteWriter {}

impl Encoder for IncompleteWriter {
    func beginRecord(_ name: String) -> Result<Void, EncodeError> { .ok(()) }
    func field<T: Encode>(_ name: String, value: T) -> Result<Void, EncodeError> {
        value.encode(to: self)
    }
    func endRecord() -> Result<Void, EncodeError> { .ok(()) }
    func beginList(count: Int) -> Result<Void, EncodeError> { .ok(()) }
    func item<T: Encode>(_ value: T) -> Result<Void, EncodeError> { value.encode(to: self) }
    func endList() -> Result<Void, EncodeError> { .ok(()) }
    func integer(_ value: Int) -> Result<Void, EncodeError> { .ok(()) }
    func string(_ value: String) -> Result<Void, EncodeError> { .ok(()) }
    func boolean(_ value: Bool) -> Result<Void, EncodeError> { .ok(()) }
    func null() -> Result<Void, EncodeError> { .ok(()) }
}
```

**Reject** `IncompleteWriter` because it does not say what happens to a
`Float64`: ``missing required method `float(_:)` ``.

### `Decoder`, `RecordDecoder` and `ListDecoder`

```finch
pub trait Decoder {
    associatedtype Record: RecordDecoder
    associatedtype List: ListDecoder
    func record(_ name: String) -> Result<Record, DecodeError>
    func list() -> Result<List, DecodeError>
    func integer() -> Result<Int, DecodeError>
    func string() -> Result<String, DecodeError>
    func boolean() -> Result<Bool, DecodeError>
    func float() -> Result<Float64, DecodeError>
    func optional<T: Decode>() -> Result<T?, DecodeError>
}

pub trait RecordDecoder {
    func field<T: Decode>(_ name: String) -> Result<Field<T>, DecodeError>
    func required<T: Decode>(_ name: String) -> Result<T, DecodeError>  // default provided
    func keys() -> [String]
}

pub trait ListDecoder {
    func next<T: Decode>() -> Result<T?, DecodeError>
}
```

A decoder implements every method too. For a kind of value that your format
does not have, return `.err(.invalidValue(...))`. The default `RecordDecoder.required(_:)` calls `field(_:)` once. It
returns the field's value, propagates a decoding error, or reports
`.missingKey(name)` if the key is absent. A key can be required even
when its value is optional.

`keys()` lists the names of the fields in the order of the source. A type that
does not know its names in advance, such as
[`OrderedDict`](collections.md#ordereddict-and-orderedset), reads its fields with
it. It has no default, because only the reader knows its source. List a name
twice if it is there twice. A `CodecValue.record` is a dictionary, so its keys
come in no fixed order. Listing a key does not read its field, so the check for
unknown keys still reports it.

`list()` opens a list at its first item, and `next()` decodes one item after
the other until it returns `nil`. The reader tells no count. An array grows
only with the items that are there, so a false count in the input reserves no
memory, and a reader can stop at a limit with an error. For a list of optionals
`.some(nil)` is an item and `nil` is the end.

A decoder that has no lists returns `Result<Never, DecodeError>` from `list()`.
`Never` has no values, so the method can only return an error. The same works
for `record(_:)`.

```finch
struct OneNumber {
    let number: Int
}

impl Decoder for OneNumber {
    func integer() -> Result<Int, DecodeError> { .ok(self.number) }
    func string() -> Result<String, DecodeError> { .err(.invalidValue("String")) }
    func boolean() -> Result<Bool, DecodeError> { .err(.invalidValue("Bool")) }
    func float() -> Result<Float64, DecodeError> { .err(.invalidValue("Float64")) }
    func record(_ name: String) -> Result<Never, DecodeError> { .err(.invalidValue(name)) }
    func list() -> Result<Never, DecodeError> { .err(.invalidValue("Array")) }
    func optional<T: Decode>() -> Result<T?, DecodeError> {
        T.decode(from: self).map { value in .some(value) }
    }
}

func main() {
    precondition(Int.decode(from: OneNumber(number: 7)) == .ok(7))
    precondition(Array<Int>.decode(from: OneNumber(number: 7)) == .err(.invalidValue("Array")))
}
```

#### Lists with items of different types

The items of a list need not have one type. A handwritten codec can take them
one by one. Ask for one more item than you need, because nothing else notices
items that are left over:

```finch
import json

struct Reading: Equatable {
    let station: String
    let degrees: Float64
}

impl Encode for Reading {
    func encode<E: Encoder>(to encoder: E) -> Result<Void, EncodeError> {
        encoder.beginList(count: 2)?
        encoder.item(self.station)?
        encoder.item(self.degrees)?
        return encoder.endList()
    }
}

impl Decode for Reading {
    static func decode<D: Decoder>(from decoder: D) -> Result<Reading, DecodeError> {
        let list = decoder.list()?
        guard let station: String = list.next()?, let degrees: Float64 = list.next()? else {
            return .err(.invalidValue("a station and its degrees"))
        }
        let more: Int? = list.next()?
        if more.isSome { return .err(.invalidValue("a station and its degrees")) }
        return .ok(Reading(station: station, degrees: degrees))
    }
}

func main() {
    let readings = [Reading(station: "North", degrees: -3.5)]
    precondition(json.encode(readings) == .ok(#"[["North",-3.5]]"#))
    let read: Result<[Reading], JsonError> = json.decode(#"[["North",-3.5]]"#)
    precondition(read == .ok(readings))
    let wrong: Result<[Reading], JsonError> = json.decode(#"[["North","cold"]]"#)
    precondition(wrong.err().map { e in f"{e}" } == .some("invalid JSON value at [0][1]: Float64"))
}
```

**Reject** an item whose type has no codec. The error is at the value that you
pass, and it names the type:

```finch,compile_fail
struct Secret { let text: String }

func write<E: Encoder>(_ encoder: E, _ secret: Secret) {
    let _ = encoder.item(secret)     // `Secret` does not conform to `Encode`
}
```

#### Read a field that must be there

```finch
import json

struct Status: Equatable {
    let note: String?
}

impl Decode for Status {
    static func decode<D: Decoder>(from decoder: D) -> Result<Status, DecodeError> {
        let record = decoder.record("Status")?
        let note: String? = record.required("note")?
        return .ok(Status(note: note))
    }
}

func main() {
    let cleared: Result<Status, JsonError> = json.decode(#"{"note":null}"#)
    precondition(cleared == .ok(Status(note: nil)))
    let missing: Result<Status, JsonError> = json.decode("{}")
    precondition(missing == .err(.missingKey("note")))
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

All three error enums are derived `Send`. `JsonError` also has `Display`
and `Debug`, so an error can go straight into a message or a derived
`Debug` type. `JsonError.path()` says [where in the input](../json-and-rust-interop.md#finding-the-value-that-failed)
the error is. It returns a `json.Path`:

```finch,ignore
pub struct Path {
    pub let steps: [PathStep]
}

pub enum PathStep {
    case key(String)
    case position(Int)
}
```

Both forms of text show the path. `==` compares only the case and its
payload. A format of your own gets paths with [`codec.ErrorPaths`](#paths-in-errors).
`toml` and `asn1` have none yet.

```finch
import json

func main() {
    let port: Result<Int, JsonError> = json.decode(#""http""#)
    if let error = port.err() {
        precondition(f"could not read the port: {error}" == "could not read the port: invalid JSON value: Int")
        precondition(f"{error!r}" == #"JsonError.invalidValue("Int")"#)
        precondition(error.path().steps.isEmpty)
    }
    let ports: Result<[String: Int], JsonError> = json.decode(#"{"web":"http"}"#)
    if let error = ports.err() {
        precondition(f"{error!r}" == #"JsonError.invalidValue("Int") at web"#)
    }
}
```

---

## `json` Module

The result type tells `json.decode` what to read. A quoted number is a
string, so decoding it as an `Int` fails.

```finch
import json

func main() {
    let counts: Result<[Int], JsonError> = json.decode("[4, 8]")
    let mixed: Result<[Int], JsonError> = json.decode(#"[4, "8"]"#)
    precondition(counts == .ok([4, 8]))
    precondition(mixed.isErr)
}
```

| Function | Signature | Description |
| :--- | :--- | :--- |
| `json.encode` | `pub func encode<T: Encode>(_ value: T, maxDepth: Int = 1000) -> Result<String, JsonError>` | Serializes `value` into strict UTF-8 JSON text. More than `maxDepth` arrays and objects inside each other are an error. |
| `json.decode` | `pub func decode<T: Decode>(_ text: String, ignoringUnknownKeys: Bool = false, maxDepth: Int = 1000) -> Result<T, JsonError>` | Strictly decodes `text` into `T`, rejecting unknown keys, duplicate keys (including `\uXXXX`-escaped duplicates), invalid types, and trailing tokens. |
| | | With `ignoringUnknownKeys: true`, accept unused keys at every record depth. Missing fields still need defaults and `null` still requires an optional. See [reading part of an API response](../json-and-rust-interop.md#reading-part-of-an-api-response) and [how deep a value can be](../json-and-rust-interop.md#how-deep-a-value-can-be). |
| `json.decodeInt` | `pub func decodeInt(_ text: String) -> Result<Int, JsonError>` | Strictly decodes a standalone JSON integer literal. |
| `json.quote` | `pub func quote(_ text: String) -> String` | Escapes and wraps `text` as a valid JSON string literal (`"..."`). |

### Integer widths

`json.encode` writes every integer width as decimal digits. `json.decode`
checks those digits against the destination type before narrowing. The same
rules apply inside arrays, optionals and record fields.

```finch
import json

func main() {
    let text = json.encode(UInt64.max).unwrapOr("")
    precondition(text == "18446744073709551615")
    let id: Result<UInt64, JsonError> = json.decode(text)
    precondition(id == .ok(UInt64.max))
    let byte: Result<UInt8, JsonError> = json.decode("256")
    precondition(byte.isErr)
}
```

A custom `Encoder` or `Decoder` exchanges signed `Int` values through
`integer`. Passing a larger unsigned value to a custom writer returns
`EncodeError.failed`. Reading an out-of-range value returns
`DecodeError.invalidValue`. Neither conversion wraps.

### Decoding a record with a default

```finch
import json

struct Event: Equatable, Encode, Decode {
    let id: Int
    let kind: String
    let retries: Int = 3
}

# func demo() -> Result<String, JsonError> {
let raw = #"{"id":7,"kind":"deploy"}"#
let event: Event = json.decode(raw)?
assert(event.id == 7 && event.retries == 3)
let out = json.encode(event)?
# return .ok(out)
# }
```

---

## Validated Wrapper Pattern

To enforce domain invariants on decode without weakening type safety, wrap a primitive in a one-field `struct` with a private field, a validating factory, and a custom `Decode` implementation:

```finch
pub struct ValidPort: Equatable, Debug {
    let raw: Int
}

impl ValidPort {
    pub static func parse(_ value: Int) -> Result<ValidPort, DecodeError> {
        if value < 1 || value > Int(UInt16.max) {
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

An omitted field keeps the old value. Sending an explicit `nil` clears an
optional field.

```finch
import codec

func main() {
    let nickname: String? = .some("Pip")
    precondition(codec.applyField(nickname, .missing) == nickname)
    precondition(codec.applyField(nickname, .present(nil)).isNone)
}
```

The `codec` module provides round-trip helpers, patch application, error predicates, and two example writers. `CodecValue` represents the values in the module's in-memory reader tests.

```finch
pub enum CodecValue {
    case null
    case boolean(Bool)
    case integer(Int)
    case string(String)
    case record([String: CodecValue])
    case list([CodecValue])
}
```

| Function | Signature | Description |
| :--- | :--- | :--- |
| `roundTripJson` | `pub func roundTripJson<T: Encode & Decode>(_ value: T) -> Result<T, JsonError>` | Encodes `value` with `json.encode` and immediately decodes it back with `json.decode`. |
| `applyField` | `pub func applyField<T>(_ current: T, _ patch: Field<T>) -> T` | Returns `current` for `.missing` and `next` for `.present(next)`. |
| `isMissingKeyError` | `pub func isMissingKeyError(_ error: JsonError) -> Bool` | `true` when `error` is `.missingKey(_)`. |
| `isUnknownKeyError` | `pub func isUnknownKeyError(_ error: JsonError) -> Bool` | `true` when `error` is `.unknownKey(_)`. |
| `encodeWithTinyWriter` | `pub func encodeWithTinyWriter<T: Encode>(_ value: T) -> Result<String, EncodeError>` | Encodes `value` using the `codec` module's reference pure-Finch record `Encoder`. |
| `encodeWithJsonWriter` | `pub func encodeWithJsonWriter<T: Encode>(_ value: T) -> Result<String, EncodeError>` | Encodes `value` using the `codec` module's reference pure-Finch JSON `Encoder`. |

Use `json.encode` for application JSON. The two writers in `codec`
show how to implement the public `Encoder` trait in Finch. Tiny writes
integers, records and lists. The example JSON writer adds strings, booleans
and null. Both return `EncodeError.failed` for a `Float64`.

```finch
import codec
import json

struct Point: Encode {
    let x: Int
    let y: Int
}

func main() {
    let point = Point(x: 1, y: 2)
    precondition(codec.encodeWithTinyWriter(point) == .ok("Point{x=1;y=2;}"))
    precondition(codec.encodeWithJsonWriter(point) == .ok(#"{"x":1,"y":2}"#))
    precondition(codec.encodeWithJsonWriter([point]) == .ok(#"[{"x":1,"y":2}]"#))
    precondition(codec.encodeWithTinyWriter([point]) == .ok("[Point{x=1;y=2;};]"))
    precondition(codec.encodeWithJsonWriter(0.5).isErr)
    precondition(json.encode([point]) == .ok(#"[{"x":1,"y":2}]"#))
}
```

---

## Write a format

A format is an `Encoder` and a `Decoder`. Every type with `Encode` and
`Decode` can then use it, with its arrays, dictionaries, sets and optionals.
This one is a part of [CBOR](https://www.rfc-editor.org/rfc/rfc8949), a binary
format. A list begins with its count. A record has no count, and the byte
`0xFF` ends it, so the writer never has to go back.

The reader first takes the bytes apart and then lets the type ask for its
values. Three things keep it safe from an input that somebody made to harm it:

- **A count reserves no memory.** Each item takes at least one byte, so the
  input ends long before a false count does.
- **`maxDepth` limits lists and records inside each other.** Each level takes
  stack.
- **A repeated key is an error.**

```finch
import bytes
import codec
import collections

func cborEncode<T: Encode>(_ value: T) -> Result<[UInt8], EncodeError> {
    let writer = CborWriter()
    value.encode(to: writer)?
    return .ok(writer.out.toBytes())
}

func cborDecode<T: Decode>(_ input: [UInt8], maxDepth: Int = 100) -> Result<T, codec.DecodeFailure> {
    let paths = codec.ErrorPaths()
    return paths.located(CborParser(input: bytes.ByteReader.fromBytes(input)).whole(maxDepth).andThen { value in
        T.decode(from: CborReader(value: value, paths: paths))
    })
}

class CborWriter {
    let out: bytes.ByteWriter = bytes.ByteWriter.empty()
}

impl CborWriter {
    // The kind is in the first three bits. A small number follows in the same byte.
    func head(_ kind: UInt8, _ number: Int) -> Result<Void, EncodeError> {
        let start = kind << 5
        if number < 24 {
            self.out.writeU8(start | UInt8(number))
        } else if number <= Int(UInt8.max) {
            self.out.writeU8(start | 24)
            self.out.writeU8(UInt8(number))
        } else if number <= Int(UInt16.max) {
            self.out.writeU8(start | 25)
            self.out.writeU16BE(UInt16(number))
        } else if number <= Int(UInt32.max) {
            self.out.writeU8(start | 26)
            self.out.writeU32BE(UInt32(number))
        } else {
            self.out.writeU8(start | 27)
            self.out.writeU64BE(UInt64(number))
        }
        return .ok(())
    }

    func byte(_ byte: UInt8) -> Result<Void, EncodeError> {
        self.out.writeU8(byte)
        return .ok(())
    }
}

impl Encoder for CborWriter {
    // A record does not say how many fields it has, so an end mark follows them.
    func beginRecord(_ name: String) -> Result<Void, EncodeError> { self.byte(0xBF) }

    func field<T: Encode>(_ name: String, value: T) -> Result<Void, EncodeError> {
        self.string(name)?
        return value.encode(to: self)
    }

    func endRecord() -> Result<Void, EncodeError> { self.byte(0xFF) }

    func beginList(count: Int) -> Result<Void, EncodeError> { self.head(4, count) }
    func item<T: Encode>(_ value: T) -> Result<Void, EncodeError> { value.encode(to: self) }
    func endList() -> Result<Void, EncodeError> { .ok(()) }

    func integer(_ value: Int) -> Result<Void, EncodeError> {
        if value < 0 { self.head(1, -1 - value) } else { self.head(0, value) }
    }

    func string(_ value: String) -> Result<Void, EncodeError> {
        let text = value.utf8.toArray()
        self.head(3, text.count)?
        self.out.writeBytes(text)
        return .ok(())
    }

    func boolean(_ value: Bool) -> Result<Void, EncodeError> { self.byte(if value { 0xF5 } else { 0xF4 }) }
    func null() -> Result<Void, EncodeError> { self.byte(0xF6) }

    func float(_ value: Float64) -> Result<Void, EncodeError> {
        self.out.writeU8(0xFB)
        self.out.writeF64BE(value)
        return .ok(())
    }
}

enum CborValue {
    case null
    case boolean(Bool)
    case integer(Int)
    case float(Float64)
    case text(String)
    case list([CborValue])
    case record(collections.OrderedDict<String, CborValue>)
}

class CborParser {
    let input: bytes.ByteReader
}

impl CborParser {
    func whole(_ maxDepth: Int) -> Result<CborValue, DecodeError> {
        let value = self.value(maxDepth)?
        return if self.input.isAtEnd() { .ok(value) } else { .err(.invalidValue("bytes after the value")) }
    }

    func value(_ depth: Int) -> Result<CborValue, DecodeError> {
        let first = self.read(self.input.readU8())?
        let kind = first >> 5
        if kind == 7 { return self.simple(first) }
        // 31 opens a list or a record that has an end mark instead of a count.
        let count: Int? = if first & 31 == 31 && kind >= 4 { nil } else { .some(self.number(first & 31)?) }
        return match (kind, count) {
            case let (0, .some(number)) => .ok(.integer(number))
            case let (1, .some(number)) => .ok(.integer(-1 - number))
            case let (3, .some(count)) => self.text(count)
            case (4, _) => self.list(count, depth)
            case (5, _) => self.record(count, depth)
            case _ => .err(.invalidValue(f"a CBOR value of kind {kind}"))
        }
    }

    func read<T>(_ part: Result<T, bytes.PackError>) -> Result<T, DecodeError> {
        part.mapError { _ in DecodeError.invalidValue("the input ends too early") }
    }

    func number(_ short: UInt8) -> Result<Int, DecodeError> {
        let number: UInt64 = match short {
            case 24 => UInt64(self.read(self.input.readU8())?)
            case 25 => UInt64(self.read(self.input.readU16BE())?)
            case 26 => UInt64(self.read(self.input.readU32BE())?)
            case 27 => self.read(self.input.readU64BE())?
            case _ => UInt64(short)
        }
        if short > 27 || number > UInt64(Int.max) { return .err(.invalidValue("Int")) }
        return .ok(Int(number))
    }

    func simple(_ byte: UInt8) -> Result<CborValue, DecodeError> {
        match byte {
            case 0xF4 => .ok(.boolean(false))
            case 0xF5 => .ok(.boolean(true))
            case 0xF6 => .ok(.null)
            case 0xFB => self.read(self.input.readF64BE()).map { number in CborValue.float(number) }
            case _ => .err(.invalidValue(f"the CBOR byte {byte}"))
        }
    }

    func text(_ count: Int) -> Result<CborValue, DecodeError> {
        let read = self.read(self.input.readExact(count))?
        guard let text = String.fromUtf8(read) else { return .err(.invalidValue("text that is not UTF-8")) }
        return .ok(.text(text))
    }

    // Whether another part follows after `read` of them.
    func hasMore(_ count: Int?, _ read: Int) -> Result<Bool, DecodeError> {
        if let count { return .ok(read < count) }
        let next = self.read(self.input.readU8())?
        if next == 0xFF { return .ok(false) }
        self.read(self.input.seek(self.input.position() - 1))?
        return .ok(true)
    }

    // A false count takes no memory. Each item needs a byte, so the input ends first.
    func list(_ count: Int?, _ depth: Int) -> Result<CborValue, DecodeError> {
        if depth == 0 { return .err(.invalidValue("too many lists and records inside each other")) }
        var items: [CborValue] = []
        while self.hasMore(count, items.count)? { items = items.appending(self.value(depth - 1)?) }
        return .ok(.list(items))
    }

    func record(_ count: Int?, _ depth: Int) -> Result<CborValue, DecodeError> {
        if depth == 0 { return .err(.invalidValue("too many lists and records inside each other")) }
        var fields = collections.OrderedDict<String, CborValue>()
        while self.hasMore(count, fields.count)? {
            guard case let .text(name) = self.value(0)? else { return .err(.invalidValue("a key that is no text")) }
            if fields.containsKey(name) { return .err(.duplicateKey(name)) }
            fields = fields.inserting(self.value(depth - 1)?, forKey: name)
        }
        return .ok(.record(fields))
    }
}

struct CborReader {
    let value: CborValue
    let paths: codec.ErrorPaths
}

struct CborRecord {
    let fields: collections.OrderedDict<String, CborValue>
    let paths: codec.ErrorPaths
}

class CborList {
    let items: [CborValue]
    let paths: codec.ErrorPaths
    var taken: Int = 0
}

impl Decoder for CborReader {
    func record(_ name: String) -> Result<CborRecord, DecodeError> {
        guard case let .record(fields) = self.value else { return .err(.invalidValue(name)) }
        return .ok(CborRecord(fields: fields, paths: self.paths))
    }

    func list() -> Result<CborList, DecodeError> {
        guard case let .list(items) = self.value else { return .err(.invalidValue("Array")) }
        return .ok(CborList(items: items, paths: self.paths))
    }

    func integer() -> Result<Int, DecodeError> {
        if case let .integer(number) = self.value { .ok(number) } else { .err(.invalidValue("Int")) }
    }

    func string() -> Result<String, DecodeError> {
        if case let .text(text) = self.value { .ok(text) } else { .err(.invalidValue("String")) }
    }

    func boolean() -> Result<Bool, DecodeError> {
        if case let .boolean(flag) = self.value { .ok(flag) } else { .err(.invalidValue("Bool")) }
    }

    func float() -> Result<Float64, DecodeError> {
        if case let .float(number) = self.value { .ok(number) } else { .err(.invalidValue("Float64")) }
    }

    func optional<T: Decode>() -> Result<T?, DecodeError> {
        if case .null = self.value { return .ok(nil) }
        return T.decode(from: self).map { value in .some(value) }
    }
}

// A field that the type does not know is ignored.
impl RecordDecoder for CborRecord {
    func field<T: Decode>(_ name: String) -> Result<Field<T>, DecodeError> {
        guard let value = self.fields[name] else { return .ok(.missing) }
        let read: Result<T, DecodeError> = T.decode(from: CborReader(value: value, paths: self.paths))
        return self.paths.inside(.key(name), read).map { value in Field.present(value) }
    }

    func keys() -> [String] { self.fields.keys() }
}

impl ListDecoder for CborList {
    func next<T: Decode>() -> Result<T?, DecodeError> {
        guard let value = self.items.get(self.taken) else { return .ok(nil) }
        let read: Result<T, DecodeError> = T.decode(from: CborReader(value: value, paths: self.paths))
        let item = self.paths.inside(.position(self.taken), read)
        self.taken += 1
        return item.map { value in .some(value) }
    }
}

struct Bird: Encode, Decode, Equatable {
    let name: String
    let eggs: [Int]
    let rings: [String: Bool]
    let colors: Set<String>
    let note: String?
}

func main() {
    let bird = Bird(name: "wren", eggs: [2, 300], rings: ["left": true], colors: #{"brown"}, note: nil)
    let written = cborEncode(bird).unwrapOr([])
    let read: Result<Bird, codec.DecodeFailure> = cborDecode(written)
    precondition(read == .ok(bird))

    // `[{_ "b": "c"}]` in the notation of the specification. `_` stands for the end mark.
    precondition(cborEncode([["b": "c"]]) == .ok([0x81, 0xBF, 0x61, 0x62, 0x61, 0x63, 0xFF]))

    // `{"birds": [1, "x"]}`, with a count for the record. The reader takes both forms.
    let wrong: Result<[String: [Int]], codec.DecodeFailure> = cborDecode(
        [0xA1, 0x65, 0x62, 0x69, 0x72, 0x64, 0x73, 0x82, 0x01, 0x61, 0x78])
    precondition(wrong.err().map { e in f"{e}" } == .some("invalid value at birds[1]: Int"))
}
```

### Paths in errors

`codec.ErrorPaths` gives a format the same paths as `json` has. Make one for
each input. Pass the result of every item and field through `inside` with its
step, and the result of the whole through `located`:

| Declaration | Meaning |
| :--- | :--- |
| `ErrorPaths()` | Collects the path of the value that failed. |
| `inside<T>(_ step: json.PathStep, _ read: Result<T, DecodeError>) -> Result<T, DecodeError>` | An error now has `step` in front of its path. A success passes unchanged. |
| `located<T>(_ read: Result<T, DecodeError>) -> Result<T, DecodeFailure>` | Gives an error its path. |
| `DecodeFailure` | Has the `reason: DecodeError` and the `path: json.Path`. Its text names both and never the value. |

The path belongs to the error that comes out. A type can try one form, drop
the error and try another, and the path of the first does not stay behind.
An error that leaves the format without `located` has no path.

---

## TOML Configuration (`import toml`)

Use `toml.parse` when the keys vary between documents. It returns a
`Result<TomlValue, TomlError>` whose successful value is a `.table`.
Use `get` to descend into a nested table and `getInt`, `getString` or
`getDatetime` to read a named field. A missing key or a different field
type gives `nil`.

```finch
import toml

func main() -> Result<Void, toml.TomlError> {
    let doc = toml.parse("[server]\nport = 8080\nstart = 2024-02-29T09:00:00Z")?
    guard let server = doc.get("server") else {
        return .err(.typeMismatch("missing server table"))
    }
    precondition(server.getInt("port") == .some(8080))
    precondition(server.getDatetime("start") == .some("2024-02-29T09:00:00Z"))
    let text = toml.stringify(doc)?
    precondition(toml.parse(text) == .ok(doc))
    precondition(toml.parse("start = 2023-02-29").isErr)
    return .ok(())
}
```

`toml.stringify` requires a table at the root and writes scalar fields
before nested sections. Once a section path reaches 80 UTF-8 bytes, the
writer uses inline values for that section's descendants. This avoids
repeating a longer header at each level of a deep document.

Dates and times use `.datetime(String)` to keep
the original offset and fractional seconds. Both reading and writing
check calendar dates, including leap days. Decimal floats round to
`Float64`. Write `inf`, `-inf` or `nan` explicitly for nonfinite values.

A long dotted key such as `server.tls.ports` creates the same nested
tables as explicit headers. Finch keeps unfinished tables and arrays
on the heap, so reading, writing and comparing values have no fixed
nesting limit. Memory use grows with the document. An unmatched opening
bracket still gives a syntax error with a line and column.

```finch
import toml

func main() {
    let key = "section.".repeating(1_024) + "port"
    let doc = toml.parse(key + " = [443]")
    guard let root = doc.ok(), let text = toml.stringify(root).ok() else {
        precondition(false)
        return
    }
    precondition(toml.parse(text) == doc)
    precondition(toml.parse(key + " = [443").isErr)
}
```

When the keys are known, decode into a Finch record. The field default
applies when the document omits `secure`. An unknown key produces a
`toml.CodecError`, and so do more than 1,000 records and lists inside each
other. Pass `maxDepth` to allow another number. A list of records becomes an
array of tables, such as `[[nests]]`. TOML has no null: a field that is `nil`
is left out, and a list with a `nil` in it is an error.

```finch
import toml

struct Server: Encode, Decode, Equatable {
    let port: Int
    let secure: Bool = true
}

func main() -> Result<Void, toml.CodecError> {
    let server: Server = toml.decode("port = 443")?
    precondition(server.secure)
    let text = toml.encode(server)?
    let restored: Server = toml.decode(text)?
    precondition(restored == server)
    return .ok(())
}
```

---

## ASN.1 values in DER and BER (`import asn1`)

An ASN.1 value has a tag, a length and some content. For example,
`[0x02, 0x01, 0x2A]` is an integer with one byte of content, the number
42. Use `parseDer` to read one value and `encodeDer` to write it.
`parseBer` also accepts some alternative encodings. DER sorts the members
of a set, so `parseDer` refuses a set in another order. All three operations
return a `Result`, so you can use `?` to return an `Asn1Error` to the caller.

```finch
import asn1

func main() -> Result<Void, asn1.Asn1Error> {
    let answer = asn1.Asn1Value.fromInt(42)
    let wire = asn1.encodeDer(answer)?
    precondition(wire == [0x02, 0x01, 0x2A])
    let restored = asn1.parseDer(wire)?
    precondition(restored.toInt() == .ok(42))

    // BER can mark the end of a sequence with two zero bytes.
    let message: [UInt8] = [0x30, 0x80, 0x02, 0x01, 0x2A, 0, 0]
    let parsed = asn1.parseBer(message)?
    precondition(parsed == .sequence([answer]))
    precondition(asn1.parseDer(message).isErr)
    let definite = asn1.encodeDer(parsed)?
    precondition(definite == [0x30, 0x03, 0x02, 0x01, 0x2A])
    return .ok(())
}
```

The reader keeps unfinished sequences, sets and explicit context tags
on the heap. The writer computes lengths from the leaves outward and
copies the encoded chunks into the output once. Neither operation has
a fixed nesting limit. Memory use grows with the document. A child
must fit entirely inside its parent, even when more input follows.
A `rawTlv` keeps its payload as opaque bytes.

Both readers reject a high tag number that starts with a zero group
(`0x80`). Only `00 00` ends an indefinite BER container. Universal tag
zero cannot stand for a member. The readers and writer check the
characters of `UTCTime` and `GeneralizedTime` without interpreting a
calendar date. Both allow digits, `+`, `-` and `Z`. Only `GeneralizedTime`
allows a decimal point or comma.

Use `ObjectIdentifier.parse` to turn a dotted name into arcs and
`.oid` to put that identifier in a value. For typed records,
`encodeRecordDer` and `decodeRecordDer` use Finch's representation of a
record as a sequence of field names and values. See the
[ASN.1 reference](../api/asn1.md) for the supported types.

```finch
import asn1

func main() -> Result<Void, asn1.Asn1Error> {
    let oid = asn1.ObjectIdentifier.parse("2.5.4.3")?
    let encoded = asn1.encodeDer(.oid(oid))?
    precondition(asn1.parseDer(encoded) == .ok(.oid(oid)))
    precondition(oid.toString() == "2.5.4.3")
    return .ok(())
}
```

---

## Text & Binary Encodings (`import encoding`)

`encoding` provides pure-Finch RFC 4648 Hex, Base64 (standard, URL-safe, no-pad), Base32, RFC 3986 percent/URL query encoding and [CSV records](#csv-records).

| API | Description |
| :--- | :--- |
| `encodeHex` / `encodeHexUpper` / `decodeHex` | Strict lowercase/uppercase hexadecimal codecs. |
| `encodeBase64` / `decodeBase64` / `encodeBase64Url` / `decodeBase64Url` | RFC 4648 Base64 codecs (standard and URL-safe). |
| `encodeBase32` / `decodeBase32` | RFC 4648 Base32 codecs. |
| `percentEncode` / `percentEncodePathSegment` / `percentDecode` | Percent-encode UTF-8 text or decode to bytes. |
| `encodeFormQuery` / `decodeFormQuery` / `decodeFormQueryBytes` | Encode or decode ordered form fields. |
| `parseCsv` / `formatCsv` / `CsvParser` | Read and write UTF-8 CSV, including incremental reads. |

```finch
import encoding

func roundTripHex(_ raw: [UInt8]) -> Result<[UInt8], encoding.EncodingError> {
    let hex = encoding.encodeHex(raw)
    return encoding.decodeHex(hex)
}
```

### Form fields

A form query keeps repeated keys in order. A space becomes `+` and a
literal plus sign becomes `%2B`. The decoder separates fields before
decoding escapes, so an escaped `&` or `=` stays inside the value.

```finch
import encoding

func main() {
    let fields = [("name", "Zoë Lee"), ("tag", "a+b"), ("tag", "x=y&z")]
    let query = encoding.encodeFormQuery(fields)
    assert(query == "name=Zo%C3%AB+Lee&tag=a%2Bb&tag=x%3Dy%26z")
    assert(encoding.decodeFormQuery(query).unwrapOr([]) == fields)
}
```

Both form decoders reject malformed escapes and invalid UTF-8. Use
`decodeFormQueryBytes` to keep each validated key and value as `[UInt8]`.
For arbitrary bytes, `percentDecode` decodes a single escaped component and
preserves a literal `+`.

### CSV records

`encoding.parseCsv(_:)` accepts a `String` and returns
`Result<[[String]], EncodingError>`. The first row is data. Fields keep
their spaces and any newlines inside quotes. LF and CRLF end unquoted
records. A trailing record terminator adds no extra row.

`encoding.formatCsv(_:)` returns `Result<String, EncodingError>`.
It writes CRLF between records, quotes fields containing a comma, quote,
CR or LF and doubles embedded quotes. Empty input yields zero records.
A row with just one empty field is written as `""` to distinguish it
from empty input.

```finch
import encoding

func main() -> Result<Void, encoding.EncodingError> {
    let rows = [
        ["name", "note"],
        ["Finch, Inc.", "one\r\ntwo"],
        ["", "said \"hello\""]
    ]
    let text = encoding.formatCsv(rows)?
    assert(encoding.parseCsv(text)? == rows)
    assert(encoding.parseCsv("\"unfinished").isErr)
    return .ok(())
}
```

Use a task-local `CsvParser` for incremental input. `push(_:)` accepts
text, and `push(bytes:)` accepts bytes that can end inside a UTF-8
sequence. Both return complete records only. The parser retains the
unfinished record, including partial quoted fields. Call `finish()`
at EOF to validate and emit a final record without a line terminator.
After a failure or finish the parser is closed.

```finch
import encoding

func main() -> Result<Void, EncodingError> {
    let parser = CsvParser.new()
    assert((parser.push("a,b\r")?).isEmpty)
    assert(parser.push("\n1,\"two")? == [["a", "b"]])
    assert((parser.push(bytes: [10, 51, 34])?).isEmpty)
    assert(parser.finish()? == [["1", "two\n3"]])
    return .ok(())
}
```

**Reject** records with zero fields, inconsistent field counts, a bare
CR outside quotes, invalid UTF-8 or malformed quoting. The error case
`EncodingError.csv(record, field, reason)` gives one-based positions.
A width error points to the first missing or extra field. For example,
`"a,b\nc"` gives `.csv(2, 2, .wrongWidth(2, 1))`. An unterminated quoted
field gives `.unclosedQuote` even when it spans several physical lines.
