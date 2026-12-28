# JSON codecs

A type describes its data with `Encode` and `Decode`. A format such as
`json` decides how to represent that data on the wire. Start with a
generated implementation, then write a decoder when you need to tell
an omitted property from an explicit `null`.

## Synthesizing `Encode`, `Decode`, and `Debug`

Request codec synthesis right in a `struct` or `enum` declaration — no macros or attributes needed:

```finch
import json
import codec

struct Point: Encode, Decode, Debug, Equatable {
    let x: Int
    let y: Int
}

func main() {
    let p = Point(x: 3, y: 4)

    let jsonText = json.encode(p).unwrapOr("ERR")
    let customText = codec.encodeWithJsonWriter(p).unwrapOr("ERR")
    print(jsonText) // {"x":3,"y":4}
    print(customText) // {"x":3,"y":4}

    let decoded: Result<Point, JsonError> = json.decode(jsonText)
    match decoded {
        case let .ok(roundTripped) => assert(roundTripped == p)
        case let .err(err) => print(f"decode failed: {err}")
    }
}
```

Synthesized `Encode` and `Decode` also work directly on structs and enums containing nested `[T]` arrays (including nested arrays such as `[[Int]]`), `[String: V]` dictionaries, `Set<T>`, and `Float64` fields — and the same synthesized `Decode` works automatically with `sql.queryOneDecoded` and `sql.queryAllDecoded` (mapping `snake_case` columns and `0`/`1` booleans):

```finch
import json

struct MetricEntry: Encode, Decode, Equatable {
    let name: String
    let ratio: Float64
}

struct Snapshot: Encode, Decode, Equatable {
    let entries: [MetricEntry]
    let labels: [String: String]
    let score: Float64
}

func main() {
    let snap = Snapshot(
        entries: [MetricEntry(name: "cache", ratio: 0.75)],
        labels: ["env": "prod"],
        score: 9.5
    )
    match json.encode(snap) {
        case let .ok(text) => {
            let back: Result<Snapshot, JsonError> = json.decode(text)
            assert(back == .ok(snap))
        }
        case .err(_) => assert(false)
    }
}
```

Synthesized `Encode`, `Decode`, and `Debug` include **all** stored fields. If a type holds a secret field (like an `AccessToken`) that must be redacted or omitted from JSON, omit `Encode` or `Debug` from the header and write a handwritten `impl` instead:

```finch
struct AccessToken {
    let raw: String
}

impl Debug for AccessToken {
    func debugDescription() -> String {
        "<redacted>"
    }
}

struct User: Debug {
    let userID: Int
    let token: AccessToken
}

impl Encode for User {
    func encode<E: Encoder>(to encoder: E) -> Result<Void, EncodeError> {
        encoder.beginRecord("User")?
        encoder.field("user_id", value: self.userID)?
        return encoder.endRecord()
    }
}
```

For a single secret value, [`mem.Secret<String>`](stdlib/observability.md#keep-a-value-secret)
already has the redacted `Debug` form and no `Encode`. It can be decoded.

## Enum cases on the wire

Finch writes the case name under `"case"`. A case with a payload also
gets a `"data"` object. Labels in the declaration become keys in that object.

```finch
import json

enum Delivery: Encode, Decode, Equatable {
    case waiting
    case delayed(minutes: Int, reason: String?)
}

func main() {
    let status = Delivery.delayed(minutes: 15, reason: nil)
    let text = #"{"case":"delayed","data":{"minutes":15,"reason":null}}"#
    precondition(json.encode(Delivery.waiting) == .ok(#"{"case":"waiting"}"#))
    precondition(json.encode(status) == .ok(text))
    let back: Result<Delivery, JsonError> = json.decode(text)
    precondition(back == .ok(status))

    let short: Result<Delivery, JsonError> = json.decode(#"{"case":"delayed","data":{"minutes":15}}"#)
    precondition(short == .err(.missingKey("reason")))
}
```

An optional value can be `null`. Its key is still required, unless the value has a default. An unlabeled
value gets its zero-based position in the whole payload, prefixed with `_`.
For example, `case arrived(city: String, Int)` gives
`{"case":"arrived","data":{"city":"Rome","_1":7}}`. Renaming a label
changes the wire format. Reordering the enum cases leaves it unchanged.

**Reject** `{"case":"waiting","data":{}}` with `.unknownKey("data")`.
The selected case has no payload. An unknown case name gives
`.invalidValue("case")`. The keys `"case"` and `"data"` are fixed.
For a different format, implement `Encode` and `Decode` yourself.

### Adding a value to a case

A key can be missing if [its value has a default](enums-and-matching.md#defaults-for-payload-values).
If all values of the case have one, `"data"` can be missing too. So a case that had no values
can get some, and the old messages still decode:

```finch
import json

enum Delivery: Encode, Decode, Equatable {
    case waiting(days: Int = 1, reason: String? = nil)
}

func main() {
    let old: Result<Delivery, JsonError> = json.decode(#"{"case":"waiting"}"#)
    precondition(old == .ok(.waiting()))
    let text = #"{"case":"waiting","data":{"days":1,"reason":null}}"#
    precondition(json.encode(Delivery.waiting()) == .ok(text))
}
```

Encoding writes every value, also one that equals its default. A program with the older
declaration rejects the new message, because it does not know the key. So update the readers first.
`"data":null` is not a missing key and stays an error.

**Reject** the following declaration at compile time. Finch must be able to
encode every case, even if a program only uses `.idle`. Here `Handle` lacks
an `Encode` implementation.

```finch,compile_fail
struct Handle { let id: Int }
enum Job: Encode {
    case idle
    case pending(Handle)
}
```

## Strict decoding rules (`json`)

Finch's `json` decoder is intentionally strict so subtle wire-format bugs fail fast instead of silently corrupting state:

1. **Omission requires a declared default** of the field, or of the value of an enum case. Missing keys without defaults fail with `.missingKey(...)`. For `let note: String? = .some("hold")`, an omitted key gives the same value as constructing the struct with that argument omitted. An explicit `"note":null` clears it.
2. **Explicit `null` requires an optional type (`T?`)** and decodes to `nil`.
3. **Unknown keys are rejected** (`.unknownKey(...)`) — typos like `"retrise"` instead of `"retries"` never pass unnoticed.
4. **Duplicate keys are rejected** (`.duplicateKey(...)`), including escaped duplicates like `"port"` and `"p\u006frt"`.
5. **Trailing bytes after a valid value are rejected** (`.invalidSyntax(...)`).
6. **Ambiguous nested optionals** (`String??` with `.some(nil)`) fail encoding with `.ambiguousNull` because JSON only has one `null`.

```finch
import json

struct SettingsInput: Decode, Debug, Equatable {
    let port: Int
    let label: String?
    let retries: Int = 3
}

// Valid: `retries` uses its default (3), `label` is `nil`
let ok: Result<SettingsInput, JsonError> =
    json.decode("{\"port\":443,\"label\":null}")

// Rejected with `.unknownKey("retrise")`
let bad: Result<SettingsInput, JsonError> =
    json.decode("{\"port\":443,\"label\":null,\"retrise\":2}")
```

### Reading part of an API response

An API can send more fields than your program uses. To keep accepting new
fields, pass `ignoringUnknownKeys: true` for that decode. This applies to
nested records too. The ordinary call and an explicit `false` keep the strict
behavior.

A field's type and its default answer separate questions. `String?` allows
a JSON `null`. Adding `= nil` also lets the sender omit that key.

```finch
import json

struct Message: Decode, Equatable {
    let role: String
    let content: String? = nil
}

struct Reply: Decode, Equatable {
    let messages: [Message]
}

func main() {
    let text = #"{"id":"r1","messages":[{"role":"assistant","score":7}]}"#
    let reply: Result<Reply, JsonError> = json.decode(text, ignoringUnknownKeys: true)
    let expected = Message(role: "assistant", content: nil)
    precondition(reply == .ok(Reply(messages: [expected])))

    let incomplete = #"{"messages":[{"content":"hello"}]}"#
    let bad: Result<Reply, JsonError> = json.decode(incomplete, ignoringUnknownKeys: true)
    precondition(bad == .err(.missingKey("role")))
}
```

The decoder skips `id` and `score`, and the missing `content` uses its default.
**Reject** the second response because `role` has no default. A wrong type,
a duplicate key or malformed JSON still fails, even if the duplicate or
syntax error occurs inside an unused field. Use strict decoding for inputs
such as a configuration file where a misspelled key should be reported.

The parser checks the whole document before `Decode` reads your fields,
unused ones too.

```finch
import json

struct Ticket: Decode, Equatable {
    let id: Int
}

func main() {
    let valid = #"{"extra":[[null]],"id":7}"#
    let ticket: Result<Ticket, JsonError> = json.decode(valid, ignoringUnknownKeys: true)
    precondition(ticket == .ok(Ticket(id: 7)))

    // A Unicode escape requires four hexadecimal digits, even inside extra.
    let broken = #"{"extra":["\u+041"],"id":7}"#
    let rejected: Result<Ticket, JsonError> = json.decode(broken, ignoringUnknownKeys: true)
    precondition(rejected.isErr)
}
```

## How deep a value can be

A comment with replies, which have replies of their own, can be of any depth.
A decoder calls itself for each level, whether it is derived or written by
hand, and each call takes stack. A text from a client could therefore stop
the whole program. `json.decode` accepts at most 1,000 arrays and objects
inside each other and returns an error with the byte offset of the next one.
Fields that the type does not have count too.

```finch
import json

struct Comment: Encode, Decode {
    let text: String
    let replies: [Comment] = []
}

func main() {
    let reply = #"{"text":"no","replies":["#
    let deep = reply.repeating(5_000) + "]}".repeating(5_000)
    let refused: Result<Comment, JsonError> = json.decode(deep)
    precondition(refused.err().map { e in f"{e}" } == .some(
        "invalid JSON: more than 1000 arrays and objects inside each other at byte offset 12000"))

    // Each comment is an object with an array in it.
    let trusted: Result<Comment, JsonError> = json.decode(deep, maxDepth: 10_000)
    precondition(trusted.isOk)
    precondition(trusted.andThen { comment in json.encode(comment) }.isErr)
    precondition(trusted.andThen { comment in json.encode(comment, maxDepth: 10_000) }.isOk)
}
```

`json.encode` has the same limit, because a program can build a deep value
one level at a time. Raise `maxDepth` only for data that you trust. A level
takes about 1 KiB of stack, and a program stops when a task needs more than
1 GiB. `toml.decode`, `toml.encode` and the record functions of `asn1` have
the same parameter and the same default.

## Finding the value that failed

An error names its place in the input. `path()` gives the keys and array
positions from the outermost value to the one at fault. For a missing,
unknown or repeated key the path ends with that key.

```finch
import json

struct Address: Decode { let city: String  let zip: Int }
struct Bird: Decode { let name: String  let nest: Address }

func main() {
    let text = #"[{"name":"wren","nest":{"city":"Bath","zip":"BA1"}}]"#
    let birds: Result<[Bird], JsonError> = json.decode(text)
    if let error = birds.err() {
        precondition(f"{error}" == "invalid JSON value at [0].nest.zip: Int")
        precondition(f"{error.path()}" == "[0].nest.zip")
        precondition(error.path().steps == [.position(0), .key("nest"), .key("zip")])
        precondition(json.encode(error.path().steps) == .ok(#"[0,"nest","zip"]"#))
    }

    let short: Result<Bird, JsonError> = json.decode(#"{"name":"wren","nest":{"zip":1}}"#)
    if let error = short.err() {
        precondition(f"{error}" == #"missing JSON key "city" at nest.city"#)
    }
    // The path is no part of the comparison.
    precondition(short.err() == .some(.missingKey("city")))
}
```

A program that answers a request can match on the case, pass `path()` on as
text or as data, and word the message itself. The error holds the names of
keys, positions and the expected type. It never holds the value, which may be
a password.

As text, a key that is not a plain name stands in brackets and quotes, as in
`prices["EUR/USD"]`. A key `"3"` is written `["3"]` and a position `[3]`.

The path is empty if the outermost value has the wrong type. A syntax error
has no path either. Its message gives the byte offset. A wrong case name of an
enum is reported at the enum and not at its `case` key.

A handwritten `Decode` needs nothing for this. Its error gets the path of the
value it was called for. An error of one of its fields already has a longer
path and keeps it. If the decoder handles an error and returns a new one, the
new one belongs to the value that the decoder reads.

```finch
import json

struct Even { let value: Int }

impl Decode for Even {
    static func decode<D: Decoder>(from decoder: D) -> Result<Even, DecodeError> {
        let value = decoder.integer()?
        if value % 2 != 0 { return .err(.invalidValue("an even number")) }
        return .ok(Even(value: value))
    }
}

struct Pairs: Decode { let sizes: [Even] }

func main() {
    let read: Result<Pairs, JsonError> = json.decode(#"{"sizes":[2,4,5]}"#)
    precondition(read.err().map { e in f"{e}" } == .some("invalid JSON value at sizes[2]: an even number"))
}
```

Input that decodes does no work for paths. Finch looks for the path once,
when `json.decode` returns an error.

## Validated wrappers

To guarantee that decoded values always satisfy your domain invariants, omit `Decode` from the struct header and delegate to your validating factory in a handwritten `impl Decode`:

```finch
enum PortError: Equatable, Debug {
    case outOfRange(Int)
}

struct Port: Equatable, Debug {
    let value: Int
}

impl Port {
    static func parse(_ raw: Int) -> Result<Port, PortError> {
        if raw < 1 || raw > 65535 {
            return .err(.outOfRange(raw))
        }
        return .ok(Port(value: raw))
    }
}

impl Decode for Port {
    static func decode<D: Decoder>(from decoder: D) -> Result<Port, DecodeError> {
        let value = decoder.integer()?
        return Port.parse(value).mapError { _ in
            DecodeError.invalidValue("Port")
        }
    }
}
```

Now `json.decode("443")` succeeds with `.ok(Port(value: 443))`, while `json.decode("0")` fails with `.err(.invalidValue("Port"))`.

## Partial update patches with `Field<T?>`

HTTP `PATCH` endpoints often need to distinguish three states for an optional field:

1. **Key omitted (`{}`):** keep the existing value unchanged.
2. **Key set to `null` (`{"name":null}`):** clear the value to `nil`.
3. **Key set to a value (`{"name":"Rae"}`):** replace the value with `.some("Rae")`.

Model that cleanly with `Field<T?>` (`.missing` vs. `.present(T?)`) inside a handwritten `Decode`:

```finch
struct Profile: Equatable, Debug {
    let name: String?
}

struct ProfilePatch {
    let name: Field<String?>
}

impl Decode for ProfilePatch {
    static func decode<D: Decoder>(from decoder: D) -> Result<ProfilePatch, DecodeError> {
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

See the [codec reference](stdlib/codecs.md) for `Encoder`, `Decoder`,
`Field<T>` and the JSON helpers. Next, [test your code and set up an editor](testing-formatting-and-editors.md).

<!-- Keep links to the Rust material in the former combined chapter usable. -->
<a id="importing-rust-crates-via-finchtoml"></a>
<a id="selected-exports-exports--"></a>
<a id="importing-a-public-cargo-crate"></a>
<a id="whole-crate-exports-exports--"></a>
<a id="values-that-cross-the-boundary"></a>
<a id="borrowing-and-consuming-a-rust-handle"></a>
<a id="designing-a-public-finch-library-around-rust"></a>
<a id="when-a-rust-library-calls-back-on-another-thread"></a>

If a Rust library supplies the data, see [Rust interop](rust-interop.md)
for [wrapping a crate](rust-interop.md#importing-a-public-cargo-crate),
[designing a Finch API](rust-libraries.md) and
[converting values](rust-values.md) or [handling callbacks](rust-closures.md).
