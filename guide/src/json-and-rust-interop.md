# JSON Codecs and Importing Rust Crates

Finch separates data codecs cleanly from wire formats: types opt into `Encode` and `Decode` (either synthesized by the compiler or handwritten), and formats like `json` or custom `Encoder`/`Decoder` writers live in ordinary library modules. When you need an existing Rust library, `finch.toml` lets you import whole crates or selected Rust exports directly as Finch modules.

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
        case let .err(err) => print("decode failed: \(err)")
    }
}
```

Synthesized `Encode` and `Decode` also work directly on structs and enums containing nested `[T]` arrays (including nested arrays such as `[[Int]]`), `[String: V]` dictionaries, and `Float64` fields — and the same synthesized `Decode` works automatically with `sql.queryOneDecoded` and `sql.queryAllDecoded` (mapping `snake_case` columns and `0`/`1` booleans):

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

An optional value can be `null`. Its key is still required. An unlabeled
value gets its zero-based position in the whole payload, prefixed with `_`.
For example, `case arrived(city: String, Int)` gives
`{"case":"arrived","data":{"city":"Rome","_1":7}}`. Renaming a label
changes the wire format. Reordering the enum cases leaves it unchanged.

**Reject** `{"case":"waiting","data":{}}` with `.unknownKey("data")`.
The selected case has no payload. An unknown case name gives
`.invalidValue("case")`. The keys `"case"` and `"data"` are fixed.
For a different format, implement `Encode` and `Decode` yourself.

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

1. **Omission requires a declared field default.** Missing keys without defaults fail with `.missingKey(...)`. For `let note: String? = .some("hold")`, an omitted key gives the same value as constructing the struct with that argument omitted. An explicit `"note":null` clears it.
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

## Importing Rust crates via `finch.toml`

Most Finch application dependencies can be written directly in Finch, but when you want to reuse a native Rust crate (for cryptography, compression, parsers, or system libraries), declare a `[rust.<module>]` section in `finch.toml`. Finch automatically generates a typed C ABI wrapper, compiles the Rust crate into a static archive, and links it into your standalone executable.

### Selected exports (`exports = [...]`)

Suppose you have a local Rust crate `rust_stats/` exposing `weighted_sum` and an `Accumulator` struct:

```rust
// rust_stats/src/lib.rs
pub fn weighted_sum(base: i64, a: i64, b: i64) -> i64 {
    base + a * 2 + b * 3
}

pub struct Accumulator {
    total: i64,
}

impl Accumulator {
    pub fn new(initial: i64) -> Self { Self { total: initial } }
    pub fn push(&mut self, value: i64) -> i64 { self.total += value; self.total }
    pub fn total(&self) -> i64 { self.total }
}
```

Export only the functions and methods you want in `finch.toml`:

```toml
[package]
name = "rust_interop_demo"
version = "0.1.0"

[rust.stats]
crate = "rust_stats"
path = "rust_stats"
exports = [
    "weighted_sum",
    "Accumulator::new",
    "Accumulator::push",
    "Accumulator::total",
]
```

Then import `stats` in Finch like any ordinary module (snake_case Rust function names are mapped to idiomatic Finch camelCase):

```finch,ignore
import stats

func main() {
    let weighted = stats.weightedSum(10, 4, 8)
    print(weighted) // 42

    let acc = stats.Accumulator.new(10)
    let _ = acc.push(12)
    let _ = acc.push(20)
    print("total=\(acc.total())") // total=42
}
```

Anything not listed in `exports` (such as internal or unsupported generic Rust helpers) is ignored cleanly and cannot be called from Finch.

### Importing a public Cargo crate

Give a Rust import a `version` instead of a local `path`. For example,
the agent in `examples/finch_agent` needs one terminal capability query.

```toml
[rust.crossterm]
crate = "crossterm"
version = "=0.29.0"
exports = ["style::available_color_count"]
```

```finch,ignore
import crossterm

func main() {
    let colors: UInt16 = crossterm.availableColorCount()
    print(colors)
}
```

Finch asks Cargo for the selected package and features on the target
platform. The generated wrapper builds against the exact version Finch
inspected. An initial check may download dependencies. Set
`CARGO_NET_OFFLINE=true` to use only previously downloaded crates.
Use an exact requirement such as `=0.29.0` to keep the same version across
fresh checkouts. This feature applies to Rust imports in `[rust.*]`.
Finch library dependencies still use local paths or workspace entries.

### Whole-crate exports (`exports = "*"`)

When a Rust crate's entire public API consists of bridge-compatible functions and types, you can export all of them at once:

```toml
[rust.math]
crate = "fast_math"
path = "../fast_math"
exports = "*"
```

If any public item in the Rust crate cannot cross the C ABI boundary (for example, an unspecialized generic Rust function), Finch reports the exact unsupported item at check time so you can switch to a selective `exports = [...]` list or add a small wrapper function in Rust.

For complete `json`, `codec`, `Field<T>`, `Encode`, `Decode`, and round-trip/patch helper signatures, see [Codecs (`json` & `codec`)](stdlib/codecs.md).

### Values that cross the boundary

Call a Rust function with the same Finch values you use elsewhere. For
example, a Rust helper can return part of the text it borrowed.

```rust
pub fn first_word(line: &str) -> Option<&str> {
    line.split_whitespace().next()
}
```

With `first_word` selected in `[rust.words]`, that signature appears to
Finch as `firstWord(_ line: String) -> String?`.

```finch,ignore
import words

func main() {
    let bird = words.firstWord("  green finch") ?? "unknown"
    precondition(bird == "green")
    precondition(words.firstWord("   ") == nil)
}
```

The wrapper copies the returned word while the borrow is still valid.
The Finch caller can keep the word even when the original string or Rust
object goes away. Empty text and `nil` remain distinct.

| Rust declaration | Finch value | What happens during a call |
| --- | --- | --- |
| `&str` or `&[u8]` parameter | `String` or `[UInt8]` | Borrow the bytes for the entire call, including any waits in Rust. Embedded zero bytes count as data. |
| `String` or `Vec<u8>` parameter | `String` or `[UInt8]` | Give Rust its own copy. The caller keeps its original value. |
| String or byte slice returned by value or by reference | `String` or `[UInt8]` | Copy into Finch storage and release the temporary Rust buffer once. |
| `Option<T>` | `T?` | Translate a presence flag. Pass `nil` or `.some(value)` as usual. |
| `Result<T, E>` or `Result<Option<T>, E>` returned | `Result<T, E>` or `Result<T?, E>` | Read only the active payload. Use `match` or `?` in Finch. |
| Owned Rust object | Opaque handle | Aliases refer to one Rust object. The last Finch release drops it unless a by-value call already consumed it. |

Rust object handles are task-local by default. `send_types` requires the
Rust compiler to establish `Send + Sync`. If the selected operations also
take mutable or consuming access, use an exclusive transfer between tasks.
Do not pass the same handle twice to a call that needs exclusive access,
or use a handle after Rust has taken it by value.

**Reject** a Rust function returning `&Widget`. An arbitrary borrowed Rust
object has no general value conversion. Select an operation returning an
owned `Widget`, or expose the data the caller needs, such as its name.

### Borrowing and consuming a Rust handle

Suppose a Rust `Label` has `value(&self) -> &str`, `append(&mut self, suffix: &str)`
and `finish(self) -> String`. The first two methods borrow the label for
the call. The third takes it apart. A Finch alias refers to the same Rust
object, so finishing it through one name ends use through all its names.

```finch,ignore
import wire

func finish(_ label: wire.Label) -> String {
    label.finish()
}

func main() {
    let label = wire.Label.new("bird")
    let alias = label
    let before = label.value()
    alias.append("song")
    precondition(before == "bird")
    precondition(finish(move label) == "birdsong")
}
```

The returned text is an independent copy. The helper calls `finish(self)`
on its parameter, so the compiler infers that its caller must transfer a
named handle with `move`. A fresh `finish(wire.Label.new("bird"))` has no
other owner and needs no marker. A consuming method uses the ordinary
`label.finish()` spelling.

**Reject** `alias.value()` after the call to `finish(move label)`, or after
`label.finish()`. **Reject** passing `label` and `alias` to a single Rust
function that takes `&mut Label` and `&Label`. Both borrows would be live
at once. Two shared `&Label` borrows are fine.

### Designing a public Finch library around Rust

Start with the smallest list of operations you need. If a name or a label
is the only awkward part, let the manifest handle it. For example, a Rust
method `pub async fn prompt(&mut self) -> Option<String>` on `Screen`
can be called as `screen.readLine()`. Finch handles the wait for input
[between Rust polls](rust-futures.md#what-wakes-the-caller). A two-argument
method can use a label to explain its second argument.

```toml
[rust.native]
crate = "agent_terminal"
path = "../terminal"
exports = ["Screen::open", "Screen::prompt", "Screen::append"]

[rust.native.renames]
"Screen::prompt" = "readLine"

[rust.native.labels]
"Screen::open" = ["model", "project", "trueColor"]
"Screen::append" = ["_", "text"]
```

Labels describe the arguments in order. The receiver takes no slot.
Write `_` to leave a position unlabeled. Bindgen supplies the type
conversions, so these changes need no forwarding methods.

Use a Finch package when the caller needs a different operation. In
`examples/finch_agent/console`, a private screen reads lines. The public
`Terminal.nextInput()` handles help locally and returns a typed command,
an ordinary prompt or `nil` for the end of input. A background worker can
request a refresh without taking over the keyboard. Here a small client
shows a status message when that happens.

```finch,ignore
import console

func run(_ terminal: console.Terminal) {
    while let input = terminal.nextInput() {
        match input {
            case .clear => terminal.show("Finch", "Ready for a new conversation.")
            case .refresh => terminal.status("Background update")
            case let .ask(text) => terminal.show("You", text)
        }
    }
}
```

The application declares a dependency on `console`. Its executable links
the Rust code transitively. **Reject** `import native` in the application
when only `console/finch.toml` declares `[rust.native]`. Each package
chooses its own direct Rust imports. Two declarations that use the same
alias in one executable must describe the same binding.

### When a Rust library calls back on another thread

Suppose a Rust library starts a worker and calls you later. A pointer
into the original Finch call would have expired. The worker might also
be an ordinary OS thread with no Finch task. Keep the callback in Rust.
Have it send owned data to a handle, then run the Finch code on the task
that owns the handle.

The example in `stress/rust_callbacks/tickets` uses a Rust `Ticket`.
The worker owns its input string. Its callback sends
a request through one channel and waits for a reply on another. Dropping
an unanswered ticket closes the reply channel so the worker can exit.

```toml
[rust.callback]
crate = "callbacks"
path = "callbacks"
send_types = ["Ticket"]
exports = [
    "Ticket::start", "Ticket::request", "Ticket::respond", "Ticket::completed",
    "Ticket::off_thread", "drops", "abandoned",
]
blocking = ["Ticket::request", "Ticket::respond", "Ticket::off_thread"]
```

There are two independent decisions here.

- `send_types` lets an instance cross a thread boundary. Rust checks
  `Send + Sync`. Because the selected `request` and `respond` methods
  take `&mut self`, Finch requires one owner at a time.
- `blocking` puts selected synchronous calls on the runtime’s bounded pool.
  Finch parks the calling task until the operation finishes. Other
  synchronous calls run on the current worker’s native stack. A blocking call
  borrows its inputs through the join, so cancellation can stay pending
  until Rust returns. Use a timeout or a way to close the operation
  when a worker could wait forever.

Here the parent gives the ticket to a child. The child calls the
ordinary Finch closure once, replies to the worker, then returns the
ticket alongside the reply. The worker wraps the reply in brackets.

```finch,ignore
import callback

func service(_ ticket: callback.Ticket, _ transform: (String) -> String) -> String {
    guard let request = ticket.request() else { return "no request" }
    return ticket.respond(transform(request)).unwrapOr("failed")
}

func answer(_ ticket: callback.Ticket) -> (callback.Ticket, String) {
    var calls = 0
    let reply = service(ticket) { text in
        calls += 1
        return "reply " + text
    }
    precondition(calls == 1)
    return (ticket, reply)
}

func main() {
    let ticket = callback.Ticket.start("finch")
    par let response = answer(move ticket)
    let (back, text) = response
    precondition(back.completed())
    precondition(text == "[reply finch]")
}
```

**Reject** `answer(ticket)` in the child or a read through an old alias
after `move ticket`. The parent uses `back` once the child returns.
**Reject** a blocking call with a task-local Rust object anywhere in
its signature, even as the error in `Result<T, E>`. A handle created on
a pool thread must be able to leave it.

If a Rust library offers a thread-safe queue with only shared `&self`
operations, the same handle can serve two tasks. In `stress/rust_callbacks/feeds`,
a Rust callback sends two owned byte arrays. Whichever task wins the
next read receives that array. The final release drops the queue once.

Run either example from the repository root. Each package includes the
Rust library, the binding manifest and the Finch program.

```sh
finch run --manifest-path stress/rust_callbacks/tickets/finch.toml
finch run --manifest-path stress/rust_callbacks/feeds/finch.toml
```

Bindgen rejects raw callback parameters such as `fn(i64) -> i64`.
There is no guarantee a third-party library will call back on the current
task or finish before the original Finch call returns.

If a Rust library already supplies a future, select a safe `pub async fn`.
The next chapter, [Calling Rust async functions from Finch](rust-futures.md),
shows how a wake resumes a task, what a timeout can cancel and when to
enable Tokio.
