# RFC — HTTP bodies in pieces

**Status** — Proposed, not implemented. *Today* describes the compiler and library at `86aa7140`
(December 2026). Examples marked `ignore` show the proposed API and do not compile. The main parts
ran in a [prototype](#what-was-checked) written in Finch.

## Summary

`http.Server` reads a whole request into memory before it calls the handler, and a handler returns
a whole reply. So 32 unfinished uploads hold 525 MB, a stranger is refused only after the last byte,
and an export has to fit in memory. This RFC adds one method to `HttpHandler`, called when the
headers have arrived. It says what to do with the body: collect it, refuse it, or read it in pieces.

```finch,ignore
let router = http.Router.builder()
    .post("/notes", atMost: 65_536) { route in save(route.request) }
    .receive(.post, "/photos", atMost: 50_000_000, within: Duration.minutes(10)) { route, body in
        guard signedIn(route.request) else { return .ok(http.Answer.text(401, "sign in first")) }
        return .ok(keepPhotos(http.MultipartReader.over(body, for: route.request)?)?)
    }
    .stream("/birds.csv") { _ in http.Answer.stream(contentType: "text/csv") { out in writeBirds(out) } }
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
file is not replaced, and the server answers `413` or `408`. **Do not act on a body before
you have read its end.** A browser may also send the same request twice, see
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
.stream("/birds.csv") { route in
    http.Answer.stream(contentType: "text/csv") { out in
        out.writeAll("name,weight\n".utf8.toArray())?
        for bird in birds.all() { out.writeAll(line(bird).utf8.toArray())? }
        return .ok(())
    }
}
```

Give `length:` if you know it, so that the browser can show progress. If the block returns an
error, the status has already been sent. The server then breaks the connection, so the client
knows that the reply is incomplete. Check what can fail *before* you return the answer.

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

## Reference-level explanation

### The API

```finch,ignore
pub trait HttpHandler: Send {
    func handle(_ request: Request) -> Response
    func upgrade(_ request: Request) -> UpgradeReply? { nil }

    /// Called when the headers have arrived. `request.body` is empty.
    func begin(_ request: Request) -> Intake { .collect(atMost: nil) }
}

pub enum Intake {
    /// Read it all, then call `handle`. Nil means the limit of the server.
    case collect(atMost: Int?)
    /// Answer now. The body is not used.
    case answer(Answer)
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
```

`Answer` has `from(response)`, `text`, `stream`, `events`, `file` and `withHeader`. `Router`
implements `begin`: `atMost:` on the existing methods gives `.collect`, `receive` gives `.receive`
and `stream`, for `GET`, gives `.answer`.

A handler that wraps another one forwards `begin`, as it forwards `upgrade` today. If it forgets,
a `receive` or `stream` route answers `501`, like a forgotten `upgrade`. It cannot go wrong silently.

### Order

1. The server reads the headers. If they ask for another protocol, `upgrade` comes first, as today.
2. It calls `begin`. A `Content-Length` above the limit is `413`, and no body byte is read.
3. `Expect: 100-continue`: the server sends `100` just before it reads the first body byte. If it
   refuses, it never sends `100`, and `curl` sends nothing. HTTP/1.0 requests are not asked. An
   unknown expectation gets `417`.
4. The block in an `Intake` runs once, on the task of the connection. The handler of a route is
   shared by all connections, so its captures must be `Send`, as today.
5. The server sends the answer, then drops what is left of the body.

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

### Time

- `within` is the whole time from `begin` until the body has ended. It cannot be extended.
- The rule of `readTimeoutMs` goes on: 30 seconds, plus time for at least 500 bytes a second. In a
  `receive` block it counts only while `read` waits, so a slow database is not the client's fault.
- **New for every reply:** the same rule for writing. A client that takes less than 500 bytes a
  second, after the first 30 seconds of waiting, is cut off. It counts only while a write waits.
  A quiet event stream is not affected.

Limits are a `Duration`, as [decided for timeouts](timeouts.md#4-units).

### An early answer

If the body has not ended when the answer is sent, the server:

1. sends the answer with `Connection: close`,
2. reads and drops until the body ends, the client closes, 5 seconds pass without a byte, or
   30 seconds pass in total,
3. closes.

`dropWithin:` on `Server.bind` changes the 30 seconds. Zero closes at once. Dropping uses one
buffer. The connection keeps its place in `maxInFlight`, as an upload does today.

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
    pub func next() -> Result<Part?, IOError>
}
```

Every byte counts against something:

| Bytes | Limit |
| --- | --- |
| Everything, with framing, skipped parts and what follows the last boundary | `atMost` of the route |
| Headers of one part, names and file names included | `maxHeaderBytes` |
| Before the first boundary | `maxHeaderBytes` |
| Number of parts, empty ones too | `maxParts` |
| Text that the program keeps | `part.text(atMost:)`, which has no default |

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
- For `HEAD` the block does not run. A body with `204` or `304` becomes a `500` before anything is sent.
- The `BodyReader` is closed before the reply starts. A handler cannot read and write at the same
  time, which browsers do not support over HTTP/1.1 either *(from memory)*. Use a WebSocket.

**If the block fails after the status**, the server resets the connection, without the last chunk.
We tried replies that break off. With chunks or a length, `fetch` failed in all three browsers while
reading the body, and `curl` exited with 18 or 56. A body that ends by closing was taken
as **complete** by all four, unless the connection was reset. That is why the server resets, and
never uses that form when it has a choice.

The error itself is not reported anywhere else. Log it in the block, as with `websocket.accept`.

### Events

`events.send(text, event:, id:)` writes one event and flushes. A line break in the text starts a new
`data:` line. One in `event` or `id` is an error. After 15 seconds of silence the server sends a comment,
which keeps proxies from closing the connection and shows when the client has left. When the server
begins to stop, it cancels the block at once, since browsers connect again by themselves. An open
stream holds one place in `maxInFlight`, as a WebSocket does.

### Files and ranges

`Answer.file` takes an open `io.File`, so the program decides which paths exist. It answers one
range with `206`, or `416` if it lies outside the file. **Several ranges get the whole file**, which
[HTTP allows](https://www.rfc-editor.org/rfc/rfc9110#section-14.2) and which avoids a known attack.
`If-Range` is compared with `etag:`. Without `etag:` such a request gets the whole file. The content
type is not guessed. A file that shrinks while it is sent is a failure after the status.

This needs one new operation, a file reader that starts at an offset.

### Cancellation and stopping

- A cancelled task closes the connection, without a last chunk and without dropping the rest.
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

- **Parallel:** each connection has its own task, and nothing is shared between them. Reader and writer stay
  on one task, because a body is one sequence of bytes with one position. The pieces are `Send`.
- **Tasks can move:** nothing depends on a thread.
- **Memory:** at most 64 KiB of headers, one piece of 16 KiB in, one out, and for a form one more
  piece and 8 KiB. The buffers of the operating system come on top.
- **Short call:** `post` stays as it is, and gets the repairs in step 1.

## Drawbacks

- `HttpHandler` has a third method, and wrappers have to forward it.
- There are two types for what a server sends, `Response` and `Answer`.
- A refused browser upload still uses the network and a place for up to 30 seconds. Strangers can
  hold places that way. They can do so today with a slow upload.
- The new write limit cuts off clients that worked before, if they are slower than 500 bytes a second.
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
- **The reply.** `Response` holds all its bytes, so the second direction needs an answer as well.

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
- **Slow clients:** one that sends or takes one byte a second loses its place in time.
- **Compile-time:** a `BodyReader` or `BodyWriter` in another task is refused.
- **Scaling:** `scripts/test-scaling.py` with uploads on one task, on one per core and on many more.

**What would stop it:** if step 1 makes small requests more than 2% slower, or if the memory grows
with the size of a body.

## Plan

Each step can land alone.

| Step | Work | Go on if |
| --- | --- | --- |
| 1 | Repairs without new API: `100 Continue`, dropping the rest after `413`, a limit for slow readers | Firefox shows the `413`, and 5 MB from `curl` do not wait a second |
| 2 | `begin`, `Intake`, `Answer` with whole bodies, `atMost:` and `receive` | A `401` comes before the body, and memory stays level for 1 GiB |
| 3 | `MultipartReader` with a native search | The worst input stays within four times |
| 4 | `Answer.stream` and `BodyWriter` | A reply that fails is seen as incomplete |
| 5 | `Answer.events` | A server with open streams stops within its grace period |
| 6 | A file reader with an offset, `Answer.file` and ranges | |

## Unresolved questions

38. **One method `begin` that returns a block, instead of the two methods from Wisps?**
    *Recommended: yes. A wrapper that forgets it fails visibly.*
39. **A new type `Answer`, instead of a stream inside `Response`?** *Recommended: yes. Middleware that
    reads a body then has to say what it does with a stream. Wisps has to change three files and one
    type name.*
40. **May the server read and drop a refused body for up to 30 seconds, by default?** *Recommended:
    yes. Otherwise Firefox shows its own error page, and may send the request twice.*
41. **May the server cut off clients that take less than 500 bytes a second?** *Recommended: yes, for
    all replies. Today one such client keeps its place for as long as it likes.*
42. **Should `MultipartReader` be in the standard library?** *Recommended: yes, beside
    `MultipartForm`.*

## Future possibilities

Keep-alive and an HTTP/2 server. Compression of streams. A client that sends a body from a
block, with the same `BodyWriter`. Reading and writing at the same time over HTTP/2.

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
- **Prototype only in part:** it reads only bodies with a length, ignores `within`, and has no events,
  files, ranges or TLS.
- **Read:** the sources and pages that are linked, and `stdlib/http` and `stdlib/io`.
- **Not tested:** Safari itself, any browser on Windows, Linux or a phone, HTTPS, proxies, HTTP/2,
  and links slower than ours. A reset can behave differently on other systems, and Chromium's
  tolerance depends on it. Dropping everything avoids the reset, so we expect the same result there.
- **Guessed:** 30 seconds, 16 KiB, 100 parts and 8 KiB are taken from other systems or chosen.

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
- [What a timeout promises](timeouts.md) and [Read SQL rows one at a time](streaming-queries.md)
