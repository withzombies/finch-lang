# RFC — HTTP bodies in pieces

**Status** — Implemented. Accepted on 23 December 2026, and all six steps of the [plan](#plan) are
done. The rules in force are in
[the HTTP chapter](../../../guide/src/stdlib/tls-and-http.md). *Today* describes the compiler and
library at `86aa7140` (December 2026). Examples marked `ignore` show the proposed API and do not compile. The main parts
ran in a [prototype](#what-was-checked) written in Finch.

## Summary

`http.Server` reads a whole request into memory before it calls the handler, and a handler returns
a whole reply. So 32 unfinished uploads hold 525 MB, a stranger is refused only after the last byte,
and an export has to fit in memory. This RFC adds one method to `HttpHandler`, called when the
headers have arrived. It says what to do with the body: collect it, refuse it, or read it in pieces.
Each way ends in an `Answer`, which can be sent whole or in pieces.

```finch,ignore
let router = http.Router.builder()
    .post("/notes", atMost: 65_536) { route in save(route.request) }
    .receive(.post, "/photos", atMost: 50_000_000, within: Duration.minutes(10)) { route, body in
        guard signedIn(route.request) else { return .ok(http.Answer.text(401, "sign in first")) }
        return .ok(keepPhotos(http.MultipartReader.over(body, for: route.request)?)?)
    }
    .answer(.get, "/birds.csv") { _ in http.Answer.stream(contentType: "text/csv") { out in writeBirds(out) } }
```

Existing handlers do not change. We also tried what browsers show when the answer comes early.
**Firefox shows it only if the server goes on reading until the upload ends.** So an early answer
saves memory and work, but with browsers it does not save the transfer.

## Motivation

### The answer waits for the last byte

```finch
import http
import io
import tasks

func main() -> Result<Void, http.HttpError> {
    let router = http.Router.builder()
        .post("/photo") { _ in http.Response.text(401, "sign in first") }
        .build()?
    let server = http.Server.bind("127.0.0.1:0", maxInFlight: 1)?
    let stop = tasks.Cancellation()
    par let serving = server.serve(router, until: stop)
    let talk = io.withConnection(f"127.0.0.1:{server.localPort()}") { socket in
        socket.writeAll("POST /photo HTTP/1.1\r\nHost: birds\r\nContent-Length: 10000000\r\n\r\n")?
        socket.writeAll("x".repeating(9_999_999))?
        let early = tasks.withTimeout(milliseconds: 1000) { socket.read(maxBytes: 100) }
        print(f"one byte missing: {if early.isOk { "answered" } else { "no answer" }}")
        socket.writeAll("x")?
        return socket.readLine()
    }
    print(f"complete: {talk!r}")
    stop.cancel()
    return serving
}
```

It prints `one byte missing: no answer` and `complete: ok("HTTP/1.1 401 Unauthorized")`. It should
answer after the headers, because the handler never looks at the body.

### What it costs

Measured on `studio` (Linux arm64, shared with other work), one run each:

| Today | Result |
| --- | --- |
| Memory of an idle server | 35 MB |
| With 32 clients that each sent all but one byte of 16 MiB | 561 MB |
| While sending one reply of 200 MB | 440 MB |
| `curl` sends 5 MB. It asks first, with `Expect: 100-continue`, and the server never replies to that | 1.04 s, and 0.04 s without asking |
| Firefox sends 20 MB, more than the limit | Its own error page, not the `413` (6 of 6) |
| One client asks for a large reply and never reads it. The server has one place | The next client had no answer after 60 s |

There is one limit for all routes, 16 MiB by default. Raising it for videos raises it for the
sign-in page. The last row is a bug on its own: `readTimeoutMs` limits a slow request, and nothing
limits a client that is slow to take its reply.

The server also writes its own refusals, such as `400`, `408` and `413`. A program cannot change
them. They have no error page, no request id and no CORS headers, and no access log sees them.

### Forms and events

`http.MultipartForm` writes a form with files, and nothing reads one. `bodyText()` returns the
raw text with its boundaries. The [Wisps](#the-design-from-wisps) framework needs file
uploads, large downloads and server-sent events, and can build none of them without copying the
server.

## Guide-level explanation

*Everything in this section is proposed.*

### A limit for one route

```finch,ignore
.post("/notes", atMost: 65_536) { route in save(route.request) }
```

The handler still gets the complete body. A larger one gets `413` and the handler is not called.
Without `atMost`, the limit of the server applies.

### Read a body as it arrives

`receive` calls the handler when the headers are there. `body` is an `io.ByteReader`:

```finch,ignore
.receive(.put, "/backup", atMost: 2_000_000_000, within: Duration.hours(1)) { route, body in
    guard isAdmin(route.request) else { return .ok(http.Answer.text(403, "not yours")) }
    let size = io.withWriter("backup.bin", mode: .atomicReplace) { file in
        io.pumpBytes(from: body, to: file)
    }?
    return .ok(http.Answer.text(201, f"{size} bytes"))
}
```

Both limits must be written. Memory stays the same for any size, because the client can only send
as fast as the handler reads.

The `?` is enough for errors. If the client sent too much, was too slow or left, `read` fails, the
file is not replaced, and the server answers `413` or `408`. A block that wants to know more asks
`body.failure`, which is `.tooLarge`, `.tooSlow`, `.malformed` or `.clientLeft`. **Do not act on a
body before you have read its end.** A browser may also send the same request twice, see
[below](#what-browsers-do-with-an-early-answer).

The reader ends with the block. Kept longer, it returns `.err(.closed)`. It has one position, so
it stays on one task. `BodyReader` exists today for replies, and the compiler already refuses this:

```text
error[E0423]: cannot share task-local `body` (`BodyReader`) across tasks
  |             scope.spawn { _ = body.read(16_384) }
  |                               ^^^^ task-local class/value cannot be shared across tasks
```

To use more cores, read pieces in the block and give *them* to other tasks.

### Read a form with files

```finch,ignore
let form = http.MultipartReader.over(body, for: route.request)?
while let part = form.next()? {
    if part.name == "title" { title = part.text(atMost: 1_000)? }
    if part.name == "photo" { io.withWriter(temporary) { file in io.pumpBytes(from: part, to: file) }? }
}
```

A part is an `io.ByteReader` too. `next` skips what is left of the part before it. `part.givenName`
is the file name that the browser sent. **Never use it as a path.**

### Send a reply in pieces

```finch,ignore
.answer(.get, "/birds.csv") { route in
    http.Answer.stream(contentType: "text/csv") { out in
        out.writeAll("name,weight\n".utf8.toArray())?
        for bird in birds.all() { out.writeAll(line(bird).utf8.toArray())? }
        return .ok(())
    }
}
```

`answer` takes any method, and `atMost:` for its body. The block gets the complete request, as with
`post`, and returns an `Answer` instead of a `Response`. So a search that arrives as a form can also
be answered in pieces.

Give `length:` if you know it, so that the browser can show progress. The status goes out with the
first piece. If the block fails later, it is too late for an error page. The server then breaks the
connection, so the client knows that the reply is incomplete. Check what can fail *before* you
write.

### Files and events

```finch,ignore
http.Answer.file(film, for: route.request, contentType: "video/mp4", etag: film.version)

http.Answer.events { events in
    for sighting in sightings.after(route.request.headers.get("last-event-id")) {
        events.send(sighting.text, event: "sighting", id: sighting.id)?
    }
    return .ok(())
}
```

`file` sends the size and answers a request for a range, so a film can be moved forward. `events`
sends each event at once and keeps the connection alive between them.

### Shape the refusals of the server

```finch,ignore
func refused(_ refusal: http.Refusal) -> http.Answer {
    log.info("refused", status: refusal.status, url: refusal.request.map { r in r.url } ?? "unknown")
    return http.Answer.from(errorPage(refusal.status))
}
```

Without this method the client gets the same short text as today.

### Wrap a handler

Middleware wraps a handler in another one. The block of a reply runs **after** `begin` has returned.
So middleware that measures or limits a request has to wrap the block too. This one lets a fixed
number of requests in. It counts a reply in pieces until its last byte is sent, and a whole one until
it is ready:

```finch,ignore
/// One request in progress. The place is free again when nobody keeps this object.
class Held { let gate: Gate }
impl Drop for Held { func drop() { self.gate.permits.release() } }

func begin(_ request: http.Request) -> http.Intake {
    if case .busy = self.gate.permits.tryAcquire() { return .answer(http.Answer.text(503, "busy")) }
    let held = Held(gate: self.gate)
    return match self.inner.begin(request) {
        case let .answer(answer) => .answer(keep(held, answer))
        case let .collect(atMost, run) => .collect(atMost: atMost, { whole in keep(held, run(whole)) })
        case let .receive(atMost, within, run) => .receive(atMost: atMost, within: within, { body in
            .ok(keep(held, run(body)?))
        })
    }
}

func keep(_ held: Held, _ answer: http.Answer) -> http.Answer {
    match answer.body {
        case .whole(_) => answer
        case let .pieces(length, run) => answer.copy(body: .pieces(length: length, { out in
            _ = held.gate
            return run(out)
        }))
    }
}
```

Use `Drop` here and not `withPermit` in the block. The block may never run, for a `HEAD` request or
when an outer wrapper returns another answer.

A framework writes the `match` with three cases once. We wanted to offer `intake.map { ... }`
instead. The compiler refuses it: a helper may pass only
[its own parameters](../../../guide/src/functions-and-closures.md#functions-that-share-an-argument)
to a closure that it was given, and here the answer comes out of `self`.

```text
error[E0421]: cannot share task-local `now` (`Answer`) across tasks
  |             case let .answer(now) => .answer(change(now))
  |                                                     ^^^ the parent still has access to this value
```

## Reference-level explanation

### The API

```finch,ignore
pub trait HttpHandler: Send {
    func handle(_ request: Request) -> Response
    func upgrade(_ request: Request) -> UpgradeReply? { nil }

    /// Called when the headers have arrived. `request.body` is empty.
    func begin(_ request: Request) -> Intake {
        .collect(atMost: nil, { whole in Answer.from(self.handle(whole)) })
    }
    /// Called when the server refuses a request by itself.
    func refused(_ refusal: Refusal) -> Answer { Answer.text(refusal.status, refusal.text) }
}

pub enum Intake {
    /// Answer now. The body is not used.
    case answer(Answer)
    /// Read it all, then run the block. Nil means the limit of the server.
    case collect(atMost: Int?, (Request) -> Answer)
    /// Give the body to the block.
    case receive(atMost: Int, within: Duration, (BodyReader) -> Result<Answer, IOError>)
}

pub struct Answer {
    pub let status: Int
    pub let headers: Headers
    pub let body: AnswerBody
}

pub enum AnswerBody {
    case whole([UInt8])
    case pieces(length: Int?, (BodyWriter) -> Result<Void, IOError>)
}

pub struct Refusal {
    pub let status: Int
    /// What the server would send.
    pub let text: String
    /// Nil if the headers were not complete or not valid.
    pub let request: Request?
}

pub enum BodyFailure { case tooLarge; case tooSlow; case malformed; case clientLeft }
```

- `Answer` has `from(response)`, `text`, `stream`, `events`, `file` and `withHeader`.
  `answer.whole()` gives the `Response` back, or `nil` for a body in pieces. Middleware that stores
  or compresses a reply starts there.
- `Answer` holds a closure, so it is not `Send` and not `Equatable`. To keep a reply in an actor or
  to compare it in a test, use `whole()`.
- **Everybody can build an `Intake`, an `Answer` and an `AnswerBody`, and take them apart.** This is
  a promise, because wrappers depend on it.
- `request.bodyUnread` is true while a body was announced and nobody has collected it. Its default is
  `false`, so existing code keeps its meaning. An `Idempotency` layer that compares bodies can then
  see that it has nothing to compare. `request.body` alone looks the same as an empty upload.
- `body.failure` is a `BodyFailure?`. The errors of `read` stay `IOError`.
- `Router` implements `begin`. `atMost:` on the existing methods and `answer` give `.collect`, and
  `receive` gives `.receive`.

A handler that wraps another one forwards `begin` and `refused`, as it forwards `upgrade` today. If it
forgets `begin`, a `receive` or `answer` route gives `501`, like a forgotten `upgrade`. If it forgets
`refused`, the client gets the short text.

### Order

1. The server reads the headers. If they ask for another protocol, `upgrade` comes first, as today.
2. It calls `begin`. For `.collect`, a `Content-Length` above the limit is `413` at once, and no body
   byte is read. For `.receive` the block runs, and its first `read` fails with `.tooLarge`.
3. `Expect: 100-continue`: the server sends `100` just before it reads the first body byte. If it
   refuses, it never sends `100`, and `curl` sends nothing. HTTP/1.0 requests are not asked. An
   unknown expectation gets `417`.
4. The block in an `Intake` runs once, on the task of the connection. The handler of a route is
   shared by all connections, so its captures must be `Send`, as today.
5. The server sends the answer and lets go of it. Only then does it drop what is left of the body, so
   a wrapper such as the one above does not count a refused upload.

**Why the `.receive` block runs although the body is too large.** A stranger then gets `401` and not
`413`, and learns nothing about the limits of the route. A body in chunks announces no size and
behaves this way in any case. The price is the work that a block does before its first `read`, for
an upload that must fail. No body byte is read for it. A `.collect` block needs the body, so there
the server can only refuse. A guard for such a route belongs in `begin`.

### When reading fails

`BodyReader` remembers its first failure. If the block then returns `.err`, the server answers:

| First failure of the body | Answer |
| --- | --- |
| More than `atMost`, also with chunks and no length | `413` |
| `within` is over, or the client is too slow | `408` |
| Bad chunk framing, or a form that `MultipartReader` refused | `400` |
| The client left | None |
| None: the block has its own error | `500`, without details |

A block that returns `.ok` decides for itself. All failures stay. A later `read` fails as well, so
half a body never looks like a whole one.

### Refusals

`refused` is called for each answer that the server gives by itself: the rows above
except "The client left", bad or oversized headers, headers that take too long, and a reply whose
block failed before anything was sent.

| Case | What happens |
| --- | --- |
| The headers are incomplete or invalid | `refusal.request` is `nil`. The server does not pass on half a request |
| No byte arrived, the TLS handshake failed, or the client left | Nobody can read an answer. The connection closes and `refused` is not called |
| `refused` takes longer than 5 seconds | It is cancelled, and the client gets `refusal.text` |
| The body of its answer fails before anything is sent | The client gets `refusal.text`. `refused` is not called again |
| It fails later | The connection is reset, as for each reply |

It returns an `Answer` and no `Result`, so it has to deal with its own errors. It runs on the task
of the connection and keeps the place in `maxInFlight`. That is why it has a time limit: anybody
can cause a refusal. Five seconds is a guess.

### Time

- `within` is the whole time from `begin` until the body has ended. It cannot be extended.
- The rule of `readTimeoutMs` goes on: 30 seconds, plus time for at least 500 bytes a second. In a
  `receive` block it counts only while `read` waits, so a slow database is not the client's fault.
  This rule has the hole that is described below: a client that quickly sends almost 16 MiB can then be
  silent for about 9 hours. So it changes to the rule for replies: 60 seconds for each 16 KiB.
- **New for every reply:** the server sends pieces of at most 16 KiB, and the client has **60 seconds
  to take each one**. `writeTimeout:` on `Server.bind` changes this, and `nil` removes it.

The clock for writing runs only while a write waits. An event stream that is silent for an hour is
not cut off, and neither is a client that waits for a slow block. After `upgrade` the server has no
part in the connection, so the limit ends there.

The rule for reading is not used for writing. There, bytes that arrived earlier buy time for later.
For a reply this means that a client that took 50 MB may then stop for a day. In the prototype such
a client was not cut off, and with a time for each piece it was. The time must not be short either.
On Linux, a client with a large buffer that took a steady 5,000 bytes a second let one write wait
for 44 seconds. The server cannot see that such a client is alive. nginx and Apache use 60 seconds
too. Over a real network, a client at 3,000 bytes a second let one write wait for 45 seconds, and one
at 1,000 bytes for 115 seconds. So 60 seconds cuts off clients below roughly 2,000 to 3,000 bytes a
second, although 16 KiB in 60 seconds looks like 270. That is accepted:
a client that is gone should not hold its place for longer.

Limits are a `Duration`, as [decided for timeouts](../open/timeouts.md#4-units).

### An early answer

If the body has not ended when the answer is sent, the server:

1. sends the answer with `Connection: close`,
2. takes a **place for dropping** and frees the place in `maxInFlight`. If no such place is free, it
   closes at once,
3. reads and drops until the body ends, the client closes, 5 seconds pass without a byte, or
   30 seconds pass in total,
4. closes.

`Server.bind` gets two settings: `dropWithin:`, 30 seconds, and `maxDropping:`, 64 places. Zero in
either closes at once. Dropping uses one buffer.

The separate places limit what refused strangers can hold. However many come, they cannot take a
place from a request that is served. They can fill the places for dropping. Then a refused visitor
sees what the first row of the next table shows: Chrome and `curl` show a `401` or `413`, Firefox
shows its own error page if the body is large, WebKit does so for most `401`, and Chrome for a
redirect. The service itself goes on.

No connection moves to another task. The server has `maxInFlight + maxDropping` workers, and one
accepts a connection only while it holds a place in `maxInFlight`.

The answer goes first, because `curl` and sometimes WebKit stop when they see it. No new socket
operation is needed: closing only the sending half first made no difference in our tests.

### What browsers do with an early answer

A server in Python answered after the headers, then did what the first column says. The body had
10 MB. "Yes" means that the answer was shown.

| After the answer, the server | curl | Chrome, 401 or 413 | Chrome, 303 | Firefox, any status | WebKit, 401 | WebKit, 303 |
| --- | --- | --- | --- | --- | --- | --- |
| closes at once | Yes ¹ | Yes | **Error** ² | **Error** | **Error**, mostly | Yes |
| half-closes, waits 1 s, closes | Yes | Yes | Not tried | **Error** ² | Yes | Yes |
| drops 256 KiB, closes | Not tried | Yes | Not tried | **Error** | **Error** ³ | Yes |
| drops 1 MiB, closes | Yes | Yes | **Error** ² | **Error** | Yes | Yes |
| **drops everything** | Yes | Yes | **Yes** | **Yes** | **Yes** | **Yes** |

¹ One of ten runs with 1 MB failed with `Broken pipe`. ² The browser sent the request **a second
time**: Firefox in nearly every run, and Chrome for each form on this Mac, but not for
`fetch` and not over the network.
³ Over the network it was shown.

- `401` was tried in every row, and `413` and `303` in three rows for Chrome and Firefox.
- With a body of 100 KB the answer was always shown. Firefox failed from 300 KB over the network, and from 1 MB on
  the Mac itself. With 1 MB, dropping 1 MiB is everything, and it worked.
- 100 MB behaved like 10 MB in Chrome, Firefox and WebKit, also when everything was dropped.
- Chrome and Firefox sent the whole body although the answer was there. `curl` stopped after about
  0.5 MB of 100 MB, and sent nothing when it had asked with `Expect`. Browsers did not ask.
- Forms and `fetch` showed the same in Chrome and Firefox.
- **Go 1.27.3** answers, half-closes and waits half a second. With 10 MB, Firefox showed its error
  page in 6 of 6 runs, and the handler ran twice for each. **Node 26.12.0** showed the answer in all.

Versions: Chrome 159.0.8154.113, Firefox 146.0.1, curl 8.23.0 and WebKit of macOS 27.2.1, on an
Apple M5 Max. Five runs for each case on `127.0.0.1`. Three runs, with up to 10 MB and without
curl, against a Linux server 13 to 26 ms away. WebKit was a web view in a small program, not
Safari: automating Safari needs a changed setting, so we left it out.

This has three consequences:

- **There is no amount that is enough.** Only the end of the body works for Firefox. So the limit
  is a time, and an upload that needs longer than 30 seconds ends in the browser's error page.
- **The goal of Wisps, a `401` after less than 1 MiB of a 1 GiB upload, holds for `curl` and not for
  browsers.** What remains is worth having: no memory, no temporary file and no work for strangers.
  A page that wants to spare the visitor the wait has to check the size in JavaScript first.
- **Refuse early, but never succeed early.** An answer such as "saved" before the end can reach
  nobody, and the browser may send the request again.

### `MultipartReader`

```finch,ignore
impl MultipartReader {
    pub static func over(_ body: BodyReader, for request: Request,
        maxParts: Int = 100, maxHeaderBytes: Int = 8_192) -> Result<MultipartReader, IOError>
    /// The next part, or nil after the last boundary. Skips what is left of the part before.
    pub func next() -> Result<Part?, IOError>
}

pub struct Part {
    /// The name of the form field.
    pub let name: String
    /// The file name that the browser sent, exactly as sent. Nil if this is not a file.
    pub let givenName: String?
    /// The content type that the browser claims. Nil if it sent none.
    pub let givenType: String?
    /// All headers of the part.
    pub let headers: Headers
}

impl io.ByteReader for Part {
    /// An empty array means the end of the part.
    func read(_ maxBytes: Int) -> Result<[UInt8], IOError>
}

impl Part {
    /// The rest of the part. More than `atMost` is a failure of the form, `413`.
    pub func bytes(atMost: Int) -> Result<[UInt8], IOError>
    /// The same as UTF-8. Other bytes are a failure of the form, `400`.
    pub func text(atMost: Int) -> Result<String, IOError>
}
```

`givenName` and `givenType` come from the client. The type can be a lie, and so can the end of the
name. There is no limit for the size of one file: count while you read, or let `atMost` of the route
hold. A form cannot be resumed, and nothing reports progress.

Every byte counts against something:

| Bytes | Limit |
| --- | --- |
| Everything, with framing, skipped parts and what follows the last boundary | `atMost` of the route |
| Headers of one part, names and file names included | `maxHeaderBytes` |
| Before the first boundary | `maxHeaderBytes` |
| Number of parts, empty ones too | `maxParts` |
| Bytes that the program keeps | `part.bytes(atMost:)` and `part.text(atMost:)`, without a default |

- It holds one piece of 16 KiB, one boundary and the headers of one part.
- The search must be linear and native, whatever the bytes are. See [Prior art](#prior-art).
- One `boundary` parameter, of 1 to 70 characters. Two are an error. So are folded headers, a line
  without CR, a part without a name, and a form without its last boundary.
- After `next`, the part before returns `.err(.closed)`.
- It takes a `BodyReader` and not any reader, so that a broken form becomes a `400`.
  `BodyReader.over(bytes)` serves tests.
- A file field that nobody filled in is an empty part with an empty `givenName`.

### Replies in pieces

- `BodyWriter` is an `io.ByteWriter`. It collects up to 16 KiB and then sends. `flush()` sends now.
  A write waits while the client is not ready, so a fast source cannot fill the memory.
- Without `length` the server uses chunks. For an HTTP/1.0 client it ends the body by closing.
- With `length`, one byte too many is an error of `writeAll`. One too few counts as a failure.
- The server owns `Content-Length`, `Transfer-Encoding` and `Connection`.
- For `HEAD` the block does not run, so a wrapper around the block does not run either.
- A body with `204` or `304` becomes a `500` before anything is sent.
- The `BodyReader` is closed before the reply starts. A handler cannot read and write at the same
  time, which browsers do not support over HTTP/1.1 either *(from memory)*. Use a WebSocket.

**What a wrapper can rely on.** We tried three wrappers together, for a time limit, a number of
requests in progress and an access log:

| What happened | Client sees | Place is free again | Line in the access log |
| --- | --- | --- | --- |
| Complete reply | All of it | After the last byte | Written after the last byte |
| The time limit ends during the reply | A reply that breaks off | Yes | "broken" |
| The client leaves | | Yes, at the next write | "broken" |
| The block fails after its first bytes | A reply that breaks off | Yes | "broken" |
| The block fails before anything is sent | `500` from `refused` | Yes | "broken", then the refusal |
| The server cancels the connection | A reply that breaks off | Yes | **None.** Cleanup ran and could count it |
| An outer wrapper returns another answer | That answer | Yes | **None** |
| `HEAD` | The headers | Yes | **None** |

- The status is sent with the first piece, not before. So a block that fails before its first
  `flush` or 16 KiB still becomes a clean `500`.
- A log wrapper calls `out.flush()` after the block and then writes its line. That means "handed to the
  operating system", not "received". For `HEAD` it logs when it wraps.
- After a cancellation only an exit action runs, and it must not wait. It can count, but not write a line.
- A time limit around the reply also ends event streams. A framework has to leave them out.

**If the block fails after the status**, the server ends the connection without the last chunk.
*As built,* it closes when the reply has chunks or a length, and resets only when the end of the
connection would mark the end of the body. macOS can lose a reset when the client's buffer is full.
We tried replies that break off. With chunks or a length, `fetch` failed in all three browsers while
reading the body, and `curl` exited with 18 or 56. A body that ends by closing was taken
as **complete** by all four, unless the connection was reset. That is why the server resets
in that form, and never uses it when it has a choice.

The error itself is not reported anywhere else. Log it in the block, as with `websocket.accept`.

### Events

`events.send(text, event:, id:)` writes one event and flushes. A line break in the text starts a new
`data:` line. One in `event` or `id` is an error. After 15 seconds of silence the server sends a comment,
which keeps proxies from closing the connection and shows when the client has left. When the server
begins to stop, it cancels the block at once, since browsers connect again by themselves. An open
stream holds one place in `maxInFlight`, as a WebSocket does.

*As built:* the server also watches the connection and cancels the block when the client closes it, even
while the stream is silent. So the access log above gets no "broken" line for an event stream.
A client that vanishes without closing is found through the comments, once the system gives up on
them. A compressed stream gets no comments, because they would damage it.

### Files and ranges

`Answer.file` takes an open `io.File`, so the program decides which paths exist. It answers one
range with `206`, or `416` if it lies outside the file. **Several ranges get the whole file**, which
[HTTP allows](https://www.rfc-editor.org/rfc/rfc9110#section-14.2) and which avoids a known attack.
`If-Range` is compared with `etag:`. Without `etag:` such a request gets the whole file. The content
type is not guessed. A file that shrinks while it is sent is a failure after the status.

This needs one new operation, a file reader that starts at an offset.

*As built:* `file.reader(at:)` and `file.size()`. Where this RFC left a choice:

- `etag:` is the plain text. The server adds the quotes. A space, a quote or a control character in
  it gives `500`, and so does a closed file or anything that is not a regular file.
- `If-None-Match` is answered with `304`, before a range is looked at. There is no
  `Last-Modified`, so a date never matches.
- Only `GET` has ranges. `HEAD` gets the headers of the whole file.
- A range that is not valid is ignored, as in RFC 9110. nginx answers `416`. An empty file has no
  ranges, as in Go.
- An `io.File` stays on one task, as before.
- *Added on 24 December 2026:* one open file for the handlers of all requests. Ryan accepted it as
  question 59. `io.SharedFile` has no position, so it is `Send`, and `Answer.file` takes it like an
  `io.File`. It has no `close`: one handler could break the replies of the others. The last owner closes it.

### Cancellation and stopping

- A cancelled task closes the connection, without a last chunk and without dropping the rest.
- Connections that only drop are closed as soon as the server begins to stop.
- `serve(until:)` gives running uploads and replies `graceMs`, as today.
- A client that leaves is noticed at the next read or write. A block that only computes goes on.

### Keep-alive and HTTP/2

The server speaks HTTP/1.1 and closes after each reply. This RFC does not change that. The API
does not mention connections, so both can come later:

| | HTTP/1.1 today | With keep-alive | With HTTP/2 |
| --- | --- | --- | --- |
| Next request | New connection | Only if the body was read to its end and the reply is complete | Independent |
| Early answer | Drop, then close | The same, or reuse if the rest was dropped | [`RST_STREAM` with `NO_ERROR`](https://www.rfc-editor.org/rfc/rfc9113#section-8.1), which clients must accept |
| Failure after the status | Reset the connection | The same | Reset the stream |
| Slow handler or client | TCP holds the sender back | The same | A window for each stream, 16 KiB at first |

### The points for the whole machine

- **Parallel:** each connection has its own task. They share only the two counts of places. Reader
  and writer stay on one task, because a body is one sequence of bytes with one position. The pieces
  are `Send`.
- **Tasks can move:** nothing depends on a thread.
- **Memory:** at most 64 KiB of headers, one piece of 16 KiB in, one out, and for a form one more
  piece and 8 KiB. A refused upload holds one buffer, in at most 64 places. The buffers of the
  operating system come on top.
- **Short call:** `post` stays as it is, and gets the repairs in step 1.

## Drawbacks

- `HttpHandler` has four methods, and wrappers have to forward them. A forgotten `refused` is not
  noticed, because the short text still appears.
- There are two types for what a server sends, `Response` and `Answer`. A framework has to choose one.
  Wisps [tried it](#what-was-checked): 37 errors in 10 files besides its tests, mostly
  `.ok(response)` that becomes `.ok(Answer.from(response))`. Two tests stopped compiling
  because `Answer` is not `Send`.
- Middleware around a reply in pieces is harder to write than around a value. Whoever forgets the
  block limits or logs only the time before the first byte, and no error says so.
- A refused browser upload still uses the network for up to 30 seconds, and one of 64 more places.
- The new write limit cuts off clients that worked before, if they take less than 16 KiB a minute.
- Every open event stream needs a place, so `maxInFlight` has to be larger than the number of viewers.

## Rationale and alternatives

### Do nothing

A program can raise `maxBodyBytes`, buy memory, and send files as the plain body with JavaScript.
The slow reader and the lost `413` would remain. Those are step 1, and worth doing in any case.

### The design from Wisps

The [Wisps RFC](#references) proposes two methods: `bodyUse(request)` chooses `.collect` or `.stream`,
then `handle(request, body:)` is called. We keep its idea, a decision after the headers, and its
`.collect(atMost:)`. We changed three things:

- **The decision carries the block.** With two methods, a router looks for the route twice, and a
  wrapper that forwards only one of them compiles. The default of the second then calls `handle` with
  an empty body, which looks like an empty upload.
- **`.answer`.** Any route can refuse before its body arrives, also one that collects.
- **Each way ends in an `Answer`.** If `.collect` led to `handle`, a route that collects could never
  reply in pieces, and middleware would have two types of result.
- **The reply.** `Response` holds all its bytes, so the second direction needs an answer as well.

### Refuse a large `Content-Length` before the block runs

This is simpler and saves the block's work. But a guard in a `receive` block would then be skipped for
exactly the requests that announce their size, and not for those in chunks. The same stranger would
get `413` or `401`, depending on how the client sends.

### A hook when the reply is done

`answer.whenDone { outcome in ... }` would run once, also for `HEAD` and for an answer that nobody
sends. It would suit a log. It cannot stop a slow block, compress it or hold a permit during it, so
wrapping is needed in any case. After a cancellation it could not wait either. One way is enough.

### Refuse new uploads when the places for dropping are full

The server could stop accepting instead of closing at once. Then strangers who upload slowly could
stop the service for everybody. A wrong error page for a refused visitor is the smaller damage.

### A lazy body on `Request`

```finch,ignore
.post("/notes") { route in http.Response.ok(route.request.body.text(atMost: 65_536)?) }
```

This is the design of Go, axum and Starlette. One kind of handler serves everything, and the body is
read when it is needed. It does not fit Finch as well:

- `Request` is a value today. It can be copied, compared, logged and sent to another task. A reader
  with a position can do none of that, so every `Request` would stay on one task.
- The second `body` would be empty or an error. Middleware that looks at a body would take it from
  the handler. axum needs a compile-time rule for this, and Starlette an error.
- All code that reads `request.body` would change, for a feature that few routes use.
- The limit moves into each handler, where it can be forgotten.

### The stream as a field of `Response`

`handle` could then return large replies, and nothing else would change. But middleware reads
`response.body`. In Wisps, three files do: compression, `ETag` and `Idempotency`. They would see an
empty array. `Idempotency` would take a large reply for an empty one and keep it for the next request.
With `Answer`, they stop compiling until they say what they do with a stream.

### A writer as an argument, as in Go

`handle(request, writer)` can do everything. It can also send the status twice, forget it, or write
after the end. A returned value cannot, and it is what Finch handlers do today.

### Drop first, then answer

Go does this for up to 256 KiB, and Wisps can do it with its own reader. The client learns nothing
until the end, so `curl` would send all of its file.

### A library instead

The server reads the body before any other code runs, so a library would need its own server.
`MultipartReader` could live outside. But `MultipartForm`, the other half, is in the standard library, and
the prior art shows how often this parser goes wrong. One that is tested well is better than several.

## Prior art

### Bodies

| System | What it does | What it teaches |
| --- | --- | --- |
| **Go** | `Request.Body` is a stream. [`MaxBytesReader`](https://pkg.go.dev/net/http#MaxBytesReader) limits it. Before an early answer the server [drops up to 256 KiB. If more is left, it answers, half-closes and sleeps 500 ms](https://github.com/golang/go/blob/master/src/net/http/server.go). The source calls this time "somewhat arbitrary" | The limit is easy to forget. The pause did not help Firefox |
| **Go**, regrets | [`ReadTimeout`](https://pkg.go.dev/net/http#Server) "does not let Handlers make per-request decisions", so most users should prefer another setting | A time for each route, from the start |
| **hyper** (Rust) | Sends `100` [on the first read](https://github.com/hyperium/hyper/blob/master/src/proto/h1/conn.rs). For an unread body it tries one read, then closes | The same rule for `100`. The rest is left to the program |
| **axum** (Rust) | The body can be [consumed once](https://github.com/tokio-rs/axum/blob/main/axum/src/docs/extract.md), so its extractor must be the last argument. [2 MB by default](https://docs.rs/axum/latest/axum/extract/struct.DefaultBodyLimit.html), but not for code that reads the stream itself | The stream is where the limit matters most. Here it cannot be left out |
| **Swift** | The [proposed server API](https://forums.swift.org/t/designing-an-http-server-api-for-swift/85255) gives the handler a reader and a sender that can be used once, checked by the compiler. The [repository](https://github.com/apple/swift-http-api-proposal) still explores "convenience APIs to make simple things easier" | A returned value gives "exactly once" without new types. Start with the simple case |
| **Vapor** (Swift) | A route says [`.collect(maxSize:)` or `.stream`](https://docs.vapor.codes/basics/routing/#body-streaming) | The model for `Intake` |
| **Node** | Sends `100` by itself, unless [`checkContinue`](https://nodejs.org/api/http.html#event-checkcontinue) is handled. `write` returns `false` when the buffer is full, and the program should wait | Backpressure that has to be asked for gets forgotten. Here a write waits |
| **ASGI, Starlette** (Python) | [`request.stream()`](https://github.com/Kludex/starlette/blob/main/docs/requests.md). After it, `body()` is an error. A server ["should raise"](https://github.com/django/asgiref/blob/main/specs/www.rst) when sending to a client that left, which only came with version 2.4 | A failed write has to be an error from the first version |
| **Tomcat** (Java) | [`maxSwallowSize`](https://tomcat.apache.org/tomcat-11.0-doc/config/http.html): drops up to 2 MiB, else "the client is unlikely to see the response" | The same problem, with a limit in bytes. Ours shows that bytes are the wrong unit |
| **JDK server** (Java) | [`sendResponseHeaders`](https://github.com/openjdk/jdk/blob/master/src/jdk.httpserver/share/classes/com/sun/net/httpserver/HttpExchange.java) takes a length. 0 means unknown, -1 means none | `Int?` instead of special numbers |
| **nginx** | [`lingering_close`](https://nginx.org/en/docs/http/ngx_http_core_module.html#lingering_close): drops for 30 s, or until 5 s without data. About `413` it says that "browsers cannot correctly display this error" | Our numbers. The sentence is true for Firefox when the time is too short |
| **nginx**, slow readers | [`send_timeout`](https://nginx.org/en/docs/http/ngx_http_core_module.html#send_timeout): 60 s "between two successive write operations, not for the transmission of the whole response". [Apache](https://httpd.apache.org/docs/2.4/mod/core.html#timeout) waits 60 s as well when "the send buffer is full" | The same rule and the same time for our writes |
| **Rack, Rails** | A reply body is [a list or a callable that gets the stream](https://github.com/rack/rack/blob/main/SPEC.rdoc). In [`ActionController::Live`](https://github.com/rails/rails/blob/main/actionpack/lib/action_controller/metal/live.rb) forgetting `close` may leave the socket "open forever", and the `ETag` middleware buffers the stream | The block owns the end. Middleware must know that a body is a stream |
| **Chromium** | After a reset it accepts [only 1xx, 4xx and 5xx](https://chromium.googlesource.com/chromium/src/+/main/net/http/http_stream_parser.cc) | Explains the `303` column: a redirect to the sign-in page is the case that breaks |

The same upload in Go. If the `MaxBytesReader` line is missing, nothing says so:

```go
func backup(w http.ResponseWriter, r *http.Request) {
    r.Body = http.MaxBytesReader(w, r.Body, 2_000_000_000)
    file, err := os.Create("backup.tmp")
    if err != nil { http.Error(w, "failed", 500); return }
    defer file.Close()
    if _, err := io.Copy(file, r.Body); err != nil { http.Error(w, "too large?", 413); return }
}
```

### Forms

| System | What happened | What it teaches |
| --- | --- | --- |
| **Go** | [CVE-2022-41725](https://pkg.go.dev/vuln/GO-2023-1569): names, headers and map entries were not counted. [CVE-2023-24536](https://pkg.go.dev/vuln/GO-2023-1705): very many small parts. [CVE-2023-45290](https://pkg.go.dev/vuln/GO-2024-2599): one long line. | Count parts and headers, not only contents |
| **Rack** | Unlimited [bytes before the first boundary](https://github.com/advisories/GHSA-p543-xpfm-54cp), [part headers](https://github.com/advisories/GHSA-wpv5-97wm-hp9c) and [uploads without a length](https://github.com/advisories/GHSA-8vqr-qjwx-82mw). [Two boundaries](https://github.com/advisories/GHSA-vgpv-f759-9wx3) and [folded headers](https://github.com/advisories/GHSA-rx22-g9mx-qrhv) were accepted | Each has a row or a rule above |
| **Rack**, ranges | Many overlapping [ranges](https://github.com/advisories/GHSA-x8cg-fq8g-mxfx) in one request | One range is enough |
| **python-multipart** | [No limit for part headers](https://github.com/advisories/GHSA-pp6c-gr5w-3c5g). In December 2026, [reading byte by byte](https://cvefeed.io/vuln/detail/CVE-2026-149228) made crafted input 100 to 340 times as expensive | The worst input must cost about as much as the usual one |
| **multer** (Rust), **busboy** (Node) | [No constraint by default](https://docs.rs/multer/latest/multer/struct.Constraints.html). Most of the [limits](https://github.com/mscdex/busboy) are `Infinity` | Defaults have to be safe |
| **Ktor** (Kotlin) | [50 MiB for a part](https://ktor.io/docs/server-requests.html#default-file-size-limit), and each part needs `dispose()` | Limits exist by default. Nothing to dispose here |

## Verification

- **Early answers:** the browser table as a script that can be repeated, against the Finch server.
  It must show the answer in every browser with 10 MB.
- **Memory:** 1 GiB in and 1 GiB out, with 1, 16 and 256 connections. The server grows by at most
  128 KiB for each connection.
- **Forms:** the output of `MultipartForm` comes back, cut at every place. Saved forms from three
  browsers. Each limit with one byte too many. Random damage is an error and never a trap.
- **Speed of the search:** 64 MiB of the worst input takes at most four times as long as zeros.
- **Order:** no `100` before the first read. A refused `curl` upload sends no body byte.
- **Failures:** each row of [the table](#when-reading-fails). A reply that fails after 1 byte, after
  one chunk and one byte before its announced length. `curl` must report each as incomplete.
- **Slow clients:** one that sends or takes one byte a second loses its place in time. So does one
  that takes 50 MB and then stops. One that takes 5,000 bytes a second gets all of its reply.
- **Wrappers:** each row of [the table](#replies-in-pieces), also with TLS. The count of requests in
  progress is zero after each.
- **Refusals:** each row of [the table](#refusals), and `401` before `413` with a length and with chunks.
- **Places for dropping:** with all of them taken, a normal request is still answered at once.
- **Compile-time:** a `BodyReader` or `BodyWriter` in another task is refused.
- **Scaling:** `scripts/test-scaling.py` with uploads on one task, on one per core and on many more.

**What would stop it:** if step 1 makes small requests more than 2% slower, or if the memory grows
with the size of a body.

## Plan

Each step can land alone.

| Step | Work | Go on if |
| --- | --- | --- |
| 1 | Repairs without new handlers: `100 Continue`, the limit for slow readers, dropping the rest after `413` in separate places | Firefox shows the `413`, 5 MB from `curl` do not wait a second, and a client that never reads loses its place |
| 2 | `begin`, `Intake`, `refused`, `Answer` with whole bodies, `atMost:`, `receive` and `bodyUnread` | A `401` comes before the body, and memory stays level for 1 GiB |
| 3 | `MultipartReader` with a native search | The worst input stays within four times |
| 4 | `Answer.stream`, `BodyWriter` and the router's `answer` | A reply that fails is seen as incomplete, and the three wrappers pass |
| 5 | `Answer.events` | A server with open streams stops within its grace period |
| 6 | A file reader with an offset, `Answer.file` and ranges | |

Wisps needs steps 1 to 4 in this order. Steps 5 and 6 can wait. `AnswerBody.pieces` exists from step 2, so
that a framework has to change its types only once. Until step 4 the server answers it with `500`.

## Unresolved questions

None. Ryan answered them on 23 December 2026, each with yes:

- **38.** One method `begin` that returns a block, instead of the two methods from Wisps. Each way
  then ends in an `Answer`, and a wrapper that forgets it fails visibly.
- **39.** A new type `Answer`, instead of a stream inside `Response`.
- **40.** The server may read and drop a refused body for up to 30 seconds. The limit of 64 separate
  places was added after the answer.
- **41 and 55.** The server cuts off a client that reads its reply too slowly: 60 seconds for each
  16 KiB, as in nginx. A program can change it. The first answer was given for 500 bytes a second, a
  rule that let a client stop for a day after a large download.
- **54.** The same rule replaces the one for slow uploads.
- **42.** `MultipartReader` belongs in the standard library, beside `MultipartForm`.

## Future possibilities

Keep-alive and an HTTP/2 server. Compression of replies in pieces: it needs a `BodyWriter` over
another one, which passes `flush` on, and gzip in pieces, because `compress` has only whole arrays.
A client that sends a body from a block, with the same `BodyWriter`. Reading and writing at the same
time over HTTP/2.

**Accepted on 24 December 2026 (question 60).** A server starts tasks when clients come and keeps 16
waiting, instead of starting one for every client it may ever serve. In the measurements a waiting server needs 8.8 MB
instead of 27.7. A request with an almost empty handler costs about 4 microseconds more, which is 9 to 12%
with 16 and 256 clients.

## What was checked

- **Run, today's Finch** at `86aa7140` on Linux arm64: the program above, `bodyText()` on a form, the
  table [What it costs](#what-it-costs) and the compiler error. Chrome and Firefox against this server.
- **Run, browsers:** both tables of browser behavior, with fresh temporary profiles, headless. Forms
  ran in a frame of the page. In WebKit they also ran as the whole page, and the table uses those.
- **Run, prototype:** `begin`, `Intake`, `Answer`, both readers and the writer, in about 400 lines of
  Finch over plain sockets, on the same machine:
  - Eight kinds of result were right: a form cut at each of 214 places, 101 parts, long part headers,
    9,000 bytes before the form, a missing last boundary, a client that left, a limit exceeded by one
    byte, and a reply that failed after its status (`curl` exit 18).
  - 1 GiB of random bytes in a form: 35.3 MB of memory, 35.2 MB when idle. Sixteen uploads of 64 MiB at
    once: 35.6 MB. A reply of 259 MB: 35.7 MB.
  - 64 MiB in a form took 0.96 s with zeros, 0.97 s with random bytes and 2.6 s with only CR, the worst
    case of its search. The machine was busy. These are single runs.
  - A `401` before 1 MB and 20 MB was shown by Chrome, Firefox and WebKit in all 30 runs.
- **Run, wrappers and refusals:** a second version of the prototype at `b130204d`, on the same machine,
  with one client script and one complete run after its last change:
  - The table of [what a wrapper can rely on](#replies-in-pieces), with a limit of 1.5 s, two requests at
    a time and a log. The number of requests in progress was zero after each row. A third
    request got `503` while two replies were being sent.
  - `refused` without a request, with one, slower than its limit (1 s there) and with a body that
    fails. A body over its limit got `401` without a key and `413` with one.
  - With two places for dropping, both held by silent uploads, a third was closed at once and a normal
    request was answered.
  - Both rules for slow readers, with 1 s instead of 60. The wait of 44 s comes from a separate script
    in Python, with 50 MB taken quickly before. With 20,000 bytes a second it was 22 s.
  - `Answer` with `==` (`E0356`) and in another task (`E0421`), `whole()`, and the refused `map`.
- **Run by the review from Wisps,** in copies of Wisps at `d3eac3a` with stand-in types, not by us:
  - The 37 errors in 10 files, and the two tests (`E0421`, `E0423`).
  - Five of its middlewares work unchanged inside a `.receive` block. `Csrf` refused with nothing read.
  - `Timeout` with 20 ms did not stop a reply of 100 ms, and `ConcurrencyLimit` with 1 let a second
    request in. That is why this RFC promises that a reply can be wrapped.
  - `Idempotency` gave the first reply for a different body with the same key. That is the reason for
    `bodyUnread`.
  - The review also proposed the block in `.collect`, `refused`, `whole()` and the separate places.
- **Prototype only in part:** it reads only bodies with a length, ignores `within`, and has no events,
  files, ranges or TLS. `bodyUnread` and `part.bytes` were not built. The time limit was tried around the
  reply and not around the block that reads. The browsers were not run again for the separate
  places: closing at once is a row of their table.
- **Read:** the sources and pages that are linked, and `stdlib/http` and `stdlib/io`.
- **Not tested:** Safari itself, any browser on Windows, Linux or a phone, HTTPS, proxies, HTTP/2,
  and links slower than ours. A reset can behave differently on other systems, and Chromium's
  tolerance depends on it. Dropping everything avoids the reset, so we expect the same result there.
- **Guessed:** 30 and 60 seconds, 16 KiB, 100 parts and 8 KiB are taken from other systems or chosen. So
  are 64 places for dropping and 5 seconds for `refused`.

## References

- Wisps RFC 0002, "File uploads", in the `finch-wisps` repository at
  `crates/wisp/rfcs/0002-uploads.md`
- [RFC 9110](https://www.rfc-editor.org/rfc/rfc9110): [`Expect`](https://www.rfc-editor.org/rfc/rfc9110#section-10.1.1)
  and [`Range`](https://www.rfc-editor.org/rfc/rfc9110#section-14.2)
- [RFC 9112, section 9.6](https://www.rfc-editor.org/rfc/rfc9112#section-9.6), why a server closes in
  stages, and [section 8](https://www.rfc-editor.org/rfc/rfc9112#section-8), incomplete messages
- [RFC 7578](https://www.rfc-editor.org/rfc/rfc7578), forms with files
- [Server-sent events](https://html.spec.whatwg.org/multipage/server-sent-events.html), with the
  advice to send a comment "every 15 seconds or so"
- [What a timeout promises](../open/timeouts.md) and [Read SQL rows one at a time](../open/streaming-queries.md)
