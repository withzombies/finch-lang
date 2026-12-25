# RFC 0014: Filling the gaps in Finch’s standard library

**Status:** Implemented. The comparisons marked *today* describe the
original audit at `1a4f209`. The [guide](../../guide/src/SUMMARY.md) follows
the current compiler. Start with the [HTTP server](../../guide/src/stdlib/tls-and-http.md),
[streaming I/O](../../guide/src/stdlib/io.md#copying-bytes-with-a-limit),
[task deadlines and scoped values](../../guide/src/stdlib/tasks.md) or
[parameterized tests](../../guide/src/testing-formatting-and-editors.md).

## Summary

The [telemetry service](../../examples/http_json_microservice.finch)
uses a router and a bounded server. The [web archiver](../../examples/web_archiver/src/crawler.finch)
downloads, hashes and compresses binary resources incrementally. Small
responses can still use the buffered API.

This RFC revisits the standard library findings in the Finch language
and standard library audit. Each row is a separate decision. The first
two have the biggest effect on the example programs.

| Priority | What a Finch program should be able to do | Library and tool changes |
| --- | --- | --- |
| 1 | [Serve requests until asked to stop](#serve-requests-until-asked-to-stop) | Route by method and path, bound active connections and drain handlers. |
| 2 | [Archive a large file](#archive-a-large-file) | Add one-way byte I/O, streaming HTTP bodies, incremental hashes and gzip. |
| 3 | [Understand a failing test](#understand-a-failing-test) | Print the values once and name each test case. This part belongs to the tools. |
| 4 | [Share a time budget](#share-a-time-budget) | Let child tasks inherit deadlines and trace information. Connect signals to cancellation and [manage child processes](0010-processes.md). |
| 5 | [Work with files and records](#work-with-files-and-records) | Add [path operations](0009-paths.md), [file and directory helpers](0005-files-and-directories.md), CSV, tar, zip and continuous watching. |
| 6 | [Make ordinary data tasks easier](#make-ordinary-data-tasks-easier) | Add repeatable sampling, UUIDs and a count with a predicate. Reuse existing collectors. |

No new keyword or prelude function is required. The proposals stand
independently of [actors](0001-actors-and-sharing.md), [noncopyable types](0008-noncopyable-types.md)
and the [iterator RFC](0002-cursors.md).

## Related proposals

| What are you trying to do? | Read |
| --- | --- |
| Run a program with user-supplied filenames | [Commands, shell syntax and pipelines](0010-processes.md#one-command-by-default) |
| Take paths apart, copy files and manage directories | [Paths](0009-paths.md) and [files and directories](0005-files-and-directories.md) |
| Decode bytes, find a delimiter or process a sequence lazily | [Text conversions](0016-string-conversions.md), [string and array operations](0015-string-and-array-search.md), [iterators](0002-cursors.md) and [ranges](0012-ranges.md) |
| Format a value or print a colored line | [Format strings](0004-f-strings.md) and [terminal styling](0017-terminal-styling.md) |
| Parse a binary message or calculate with negative values | [Byte order](0003-endianness.md) and [floor, modular and saturating arithmetic](0006-floor-division.md) |
| Draw a sample and replay a test | [Random sources, algorithms and aliases](0011-random.md) |
| Parse IP addresses or look up a host | [IP and DNS](0007-ip-and-dns.md) |
| Share mutable state or protect ownership | [Actors and sharing](0001-actors-and-sharing.md) and [noncopyable types](0008-noncopyable-types.md) |
| Store a closure that several tasks can call | [Sendable closures](0019-sendable-closures.md), not accepted |
| Put a value inside a string | [One string interpolation](0020-one-string-interpolation.md), implemented |
| Keep a secret out of logs and traces | [Secrets in logs](0021-log-privacy.md), implemented |
| Maintain the library or verify a fix | [Runtime builtins](0013-runtime-builtins.md), [test-only imports](0018-test-only-imports.md) and [Kani checks and native regressions](../kani-regressions.md) |

## Serve requests until asked to stop

### What works today

Finch has [fixed-count helpers](../../stdlib/http/http.finch) for HTTP/1.1.
`serveOnce` accepts one connection. `serveN` handles a fixed number
in sequence. `serveConcurrent` starts a child for each accepted
connection. Its `maxRequests` limits how many times the accept loop
runs. With `maxRequests: 10` the loop ends after ten attempts. A
service limited to ten active connections should accept an eleventh
request as soon as a slot is free.

Here is a complete handler for one path. The test calls it directly
without opening a socket. The `serve` helper shows how to put the
same handler behind a listener.

```finch
import http
import io

struct Health {}

impl http.HttpHandler for Health {
    func handle(_ request: http.Request) -> http.Response {
        if request.url != "/health" { return http.Response.statusOnly(404) }
        if request.method != .get {
            return http.Response.statusOnly(405).withHeader("Allow", "GET")
        }
        return http.Response.ok("ok")
    }
}

func serve(_ listener: Listener) -> Result<Int, http.HttpError> {
    return http.serveConcurrent(listener, maxRequests: 10, handler: Health())
}

func main() {
    let handler = Health()
    precondition(handler.handle(http.Request.get("/health")).status == 200)
    precondition(handler.handle(http.Request.post("/health")).status == 405)
    precondition(handler.handle(http.Request.get("/other")).status == 404)
}
```

The [telemetry example](../../examples/http_json_microservice.finch)
goes further. It splits a request line, looks up the content length
and calls `readLine()` once for a nonempty body. One JSON value can
span several lines. The server should handle the message boundaries.
The application should decide what to do with a telemetry event.

### A router you can test without a port

**Implemented.** Build a router once. It implements `http.HttpHandler`,
so `handle` remains the entry point for both tests and servers.

```finch
import http

struct UserReply: Encode {
    let id: String
    let active: Bool = true
}

func routes() -> Result<http.Router, http.HttpError> {
    return http.Router.builder()
        .get("/health") { _ in http.Response.ok("ok") }
        .get("/users/{id}") { request in
            guard let id = request.pathParam("id") else {
                return http.Response.statusOnly(400)
            }
            return http.Response.json(200, UserReply(id: id))
                .unwrapOr(http.Response.statusOnly(500))
        }
        .build()
}

func main() -> Result<Void, http.HttpError> {
    let router = routes()?
    let user = router.handle(http.Request.get("/users/42?full=1"))
    precondition(user.status == 200)
    let wrong = router.handle(http.Request.post("/health"))
    precondition(wrong.status == 405)
    precondition(wrong.headers.get("Allow") == .some("GET"))
    precondition(router.handle(http.Request.get("/missing")).status == 404)
    return .ok(())
}
```

A route closure receives a `RoutedRequest` with the original
`Request` and its path parameters. Here `pathParam("id")` returns
`.some("42")`. The handler checks the result because [`Response.json`](../../stdlib/http/http.finch)
returns a `Result`. A handler always returns one `Response`.

- Match the path without its query. A parameter consumes one nonempty
  segment. Split into segments before decoding each one once. Reject
  malformed escapes. Keep the original URL available to the handler.
- Prefer a literal like `/users/me` over `/users/{id}`. **Reject** two
  routes for the same method and path shape, such as `/users/{id}`
  and `/users/{name}`. Return `.invalidRoute` from `build()` with
  both patterns before binding a socket.
- Return `404` for a missing path. For a known path with the wrong
  method return `405` and list the allowed methods in `Allow`, as
  [HTTP requires](https://www.rfc-editor.org/rfc/rfc9110.html#section-15.5.6).
- Keep the route table immutable after construction. Handlers can run
  concurrently. Apply Finch’s existing parallel capture checks to
  their closures. **Reject at compile time** a handler that captures
  a task-local file. For database access, capture a shareable pool
  and check out one session for the request.

### Who owns the listener?

**Implemented.** A server owns its listener. Here the caller supplies a
[stop signal](#stop-on-control-c) separately from the concurrency limit.

```finch
import http
import tasks

func serve(_ router: http.Router, until stop: tasks.Cancellation)
    -> Result<Void, http.HttpError> {
    let server = http.Server.bind("127.0.0.1:8080", maxInFlight: 64)?
    return server.serve(router, until: stop)
}
```

Reserve a slot before accepting. Keep it through reading, handling,
writing and closing the connection. With all 64 slots occupied,
wait for one to become free. A failed accept also releases its slot.
Reject a nonpositive limit at startup. Reuse the HTTP/1.1 reader and
writer. Enforce configurable header and body byte limits while parsing,
before allocating a buffer for the whole request.

A stop request wakes a blocked accept or a wait for a slot. Close the
listener, let admitted handlers finish within a grace period, then
request cancellation of the remaining work and wait for cleanup.
A malformed request only ends its connection. A listener failure
must reach the caller after cleanup.

The [telemetry example](../../examples/http_json_microservice.finch)
uses this router for `POST /ingest`, `GET /stats` and `GET /query?tag=…`.
Its clients send multiline JSON and check SQLite results. The
[native regression tests](../../crates/finchc/tests/plan_milestones_e2e.rs)
exercise a slow handler with one worker, malformed or oversized
requests, idle shutdown, forced cancellation and listener failure.

## Archive a large file

### Choosing when to buffer

The [crawler](../../examples/web_archiver/src/crawler.finch)
buffers bounded text for rewriting. The [binary transfer](../../examples/web_archiver/src/storage.finch)
writes and hashes chunks, optionally producing a gzip sidecar.

*Today.* This small version uses a mock HTTP client. It downloads
the three bytes of `abc`, hashes them, compresses them and checks
that decompressing returns the original bytes.

```finch
import http
import hash
import compress

func main() -> Result<Void, String> {
    let client = http.mockClient([("/logo", http.Response.ok("abc"))])
    let reply = client.get("https://example.test/logo").mapError { _ in "GET failed" }?
    precondition(reply.status == 200)
    let bytes = reply.body
    let digest = hash.sha256Hex(bytes)
    let gz = compress.gzip(bytes).mapError { _ in "gzip failed" }?
    let restored = compress.gunzip(gz).mapError { _ in "gunzip failed" }?
    precondition(restored == bytes)
    precondition(bytes.count == 3)
    print(digest)
    return .ok(())
}
```

The printed digest begins with `ba7816bf`. The same code on a large
file has to wait for the entire [`Response.body`](../../stdlib/http/http.finch)
before it can start the hash.

### A source only has to read and a sink only has to write

**Implemented.** [`io.pumpBytes`](../../guide/src/stdlib/io.md#copying-bytes-with-a-limit)
reads up to 16 KiB at a time. It writes each chunk before reading again.
A source can just read and a sink can just write.

```finch
import io

func transfer<R: io.ByteReader, W: io.ByteWriter>(
    _ input: R, to output: W, limit: Int
) -> Result<Int, io.IOError> {
    let source = io.limitReader(input, maxBytes: limit)
    return io.pumpBytes(from: source, to: output)
}
```

A positive size asks for **up to** that many bytes. A short read is
data. Only `.ok([])` signals a clean end. A write succeeds after the
writer accepts every byte. `pumpBytes` returns the number copied or the
first error. The caller still owns closing and finishing the endpoints.

`io.ByteTransport` inherits both `ByteReader` and `ByteWriter`. A
positional `io.Reader` only needs the former, and a file output or
compressor only needs the latter. `bytes.ByteWriter` is a concrete
buffer that implements `io.ByteWriter`. Neither trait requires `Send`.
The [scoped copy example](../../examples/scoped_copy.finch) uses both.

### A download with a size limit

**Implemented.** The client lends the program a response head and a body
reader for one call. `head` holds the status and headers. `body`
delivers bytes as requested. The two in-memory destinations below
let a test inspect the result. The real archiver supplies temporary
file writers to the same `save` function.

```finch
import bytes
import compress
import hash
import http
import io

struct Receipt {
    let size: Int
    let digest: String
}

enum SaveError {
    case status(Int)
    case io(IOError)
}

func save<R: io.ByteReader, W: io.ByteWriter, G: io.ByteWriter>(
    _ head: http.ResponseHead,
    _ body: R,
    raw: W,
    compressed: G
) -> Result<Receipt, SaveError> {
    guard head.status == 200 else { return .err(.status(head.status)) }
    let input = io.limitReader(body, maxBytes: 50_000_000)
    let digest = hash.Sha256.streaming()
    let gzip = compress.gzipWriter(compressed)
    let outputs = io.teeWriter(raw, io.teeWriter(digest, gzip))

    let size = io.pumpBytes(from: input, to: outputs)
        .mapError { e in SaveError.io(e) }?
    gzip.finish().mapError { e in SaveError.io(e) }?
    return .ok(Receipt(size: size, digest: digest.finalizeHex()))
}

func main() -> Result<Void, http.BodyError<SaveError>> {
    let client = http.mockClient([("/logo", http.Response.ok("abc"))])
    let request = http.Request.get("https://example.test/logo")
    let raw = bytes.ByteWriter.empty()
    let gz = bytes.ByteWriter.empty()
    let receipt = client.withResponseBody(request) { head, body in
        save(head, body, raw: raw, compressed: gz)
    }?
    precondition(receipt.size == 3)
    precondition(receipt.digest == hash.sha256Hex(raw.toBytes()))
    precondition(compress.gunzip(gz.toBytes()).ok() == .some(raw.toBytes()))
    return .ok(())
}
```

Each chunk goes to the original file, the hash and the gzip writer.
The digest therefore describes the bytes in the original file.
`finish()` writes the gzip trailer and can fail. It must run before
success is reported, while a write can still suspend.

| Event | Required behavior |
| --- | --- |
| Exactly 50,000,000 bytes | Confirm the next read is empty. Finish successfully. |
| One extra byte | Probe at most one byte beyond the cap. Return `IOError.limitExceeded`. Never give the extra byte to a writer. |
| A sink fails after another accepted a chunk | Stop reading. Some sinks may already contain a prefix. Discard staged files and record no successful manifest row. |
| The callback returns early or is cancelled | Stop the transfer, release its resources and wait for any producer. Reuse the connection only if the transport knows the message is complete. |

Reject negative limits before reading. A limit of zero accepts an
empty source only. Adding `.limitExceeded` to `IOError` requires
updating exhaustive matches in the standard library and examples.

The [streaming client](../../guide/src/stdlib/tls-and-http.md#reading-a-response-in-chunks)
distinguishes `.request(HttpError)` from `.consumer(E)`. Retries stop
before the callback starts. **Reject** escaping readers, including
ones saved in a closure, using the [borrowed cursor](0002-cursors.md#what-the-compiler-rejects)
lifetime checks. The mock and green HTTP/1.1 transport implement
`StreamingTransport`. The native transport remains buffered.

The [archiver](../../guide/src/projects/website-archiver.md)
limits decoded bytes after incremental gzip decompression. It hashes
rewritten text and streams binary assets into staged files. It publishes
the gzip sidecar and original before inserting a row. Publication
records let it reconcile with SQLite after a failure or interruption.
Tests cover a competing writer at either rename, partial writes and a
failed SQL insert.

The [loopback test](../../crates/finchc/tests/plan_milestones_e2e.rs)
generates 64 KiB and 2 MiB downloads with one slow file sink. The
producer waits after its first block until the sink confirms a real
write. Both sizes keep each pull and write at or below 16 KiB. The
HTTP reader keeps one bounded input buffer per active transfer.

The [archiver measurement](../../examples/web_archiver/measure_streaming.py)
drives a chunked gzip response through decompression, digest, recompression,
staged publication and SQLite. With one active worker on macOS arm64, the
release archiver used 19.69 MiB peak resident memory for a 1 MiB binary
and 19.94 MiB for 40 MiB. The [reproduction steps](../../guide/src/projects/website-archiver.md#measuring-a-single-binary-download)
explain what the measurement includes.

## Understand a failing test

**Implemented** — See [explaining failures](../../guide/src/testing-formatting-and-editors.md#explaining-a-failed-comparison)
and [running tests with different arguments](../../guide/src/testing-formatting-and-editors.md#running-tests-with-different-arguments).

Previously, with `let n = 41` and `#expect(n == 42)`, `finchc test`
reported `assertion failed: #expect(n == 42)`. To find out what `n`
was, you had to change the test or open a debugger.

The runner keeps the expression and source location and shows both values
for a failed comparison.

```text
#expect(n == 42) failed
  n was 41
  expected 42
```

The compiler must save each operand **as it is evaluated**, in order,
and compare those saved values. Never call a function a second time
to explain its result. Preserve short-circuit evaluation. Render
`Debug` values on failure only, with length limits. If a type has no
`Debug` implementation, keep the original expression and location.
Use the [same debug output as `!r`](0004-f-strings.md#inspect-a-value)
including the same quoting and escaping rules for strings.

`@Test(arguments:)` adds named, independently rerunnable cases.
For example, the test
runner can show exactly which status fell on the wrong side of the
success range.

```finch
import http

@Test(arguments: [(199, false), (200, true), (299, true), (300, false)])
func successStatus(_ status: Int, _ expected: Bool) {
    #expect(http.Response.statusOnly(status).isSuccess() == expected)
}
```

The compiler checks each row against the signature and points to a bad
argument at compile time. Case names include the zero-based index and
argument spelling. Use `finch test 'successStatus[2]'` to rerun one.
Serial execution in a shared process remains the default. After a trap,
the remaining cases share a fresh process. Use `--jobs 2` to run
independent cases in up to two processes. The [package tests](../../crates/finch-pkg/tests/finch_cli_e2e.rs)
and [single-file tests](../../crates/finchc/tests/cli_driver_e2e.rs)
compare case names, failure counts and indexed reruns in both modes.

Treat `@Bench` and `finch bench`, fuzzing with saved failing inputs,
and coverage reports as later tooling work. A useful first benchmark
would report bytes per second and peak memory for the archiver.

## Share a time budget

### Let children see the time left

*Today.* [`tasks.withTimeout`](../../guide/src/stdlib/tasks.md#taskswithtimeout)
can cancel and drain an operation already. The following example
checks that a failure from the operation stays distinguishable from
a timeout.

```finch
import tasks

func main() {
    let result = tasks.withTimeout(milliseconds: 500) { () -> Result<Int, String> in
        return .err("offline")
    }
    match result {
        case let .err(.operation(message)) => precondition(message == "offline")
        case _ => precondition(false)
    }
}
```

Give the whole request one deadline, measured with a
monotonic clock. A 500 ms timeout that has already spent 350 ms on
HTTP leaves at most 150 ms for a database write.

| Next operation | Effective budget at that point |
| --- | --- |
| A SQL call with its own 2 s timeout | 150 ms |
| A child with its own 40 ms timeout | 40 ms |
| A retry after waiting another 100 ms of the original 150 ms | 50 ms |
| A new operation when the budget is gone | Fail immediately without starting I/O. |

Store the earliest deadline on the task. Copy it into children when
they start, including stream workers. Recompute the remaining time
before each wait or retry. Never pass an expired budget as a zero
timeout to an API where zero disables the timer. Preserve the current
`.expired` and `.operation(error)` distinction. Cleanup may still
finish after the deadline.

### Keep a trace ID with a task

The [crawler’s context](../../examples/web_archiver/src/crawler.finch)
contains a parent span alongside a filesystem, HTTP client and other
dependencies. A trace ID should follow the work across worker threads.
A test should still be able to supply its own client and filesystem.

A `tasks.Scoped<T>` key stores a default. A call to
`withValue` binds a shareable value to the current task and its
children. A logger can keep the key once and read the ID on each log
call. No request ID parameter has to pass through unrelated helpers.

```finch
import tasks

func main() {
    let traceID = tasks.Scoped<String>(default: "outside")
    traceID.withValue("request-7") {
        par let child = traceID.value()
        traceID.withValue("nested") {
            precondition(traceID.value() == "nested")
        }
        precondition(child == "request-7")
        precondition(traceID.value() == "request-7")
    }
    precondition(traceID.value() == "outside")
}
```

Children inherit the binding at launch. Restore the previous binding
on every exit. A later task on the same worker must see its own
values. **Reject** a key carrying a task-local file. A binding is
immutable. A `Send` class containing an atomic can still have
internal state. Start with trace IDs and span metadata.

### Stop on Control-C

The existing [`ProcessSignal`](../../stdlib/process/process.finch)
describes how a child process ended. A running server needs to
respond to signals sent to **itself**.

The following helper uses the server from the
[listener example](#who-owns-the-listener). It hands the server a
standard [cancellation token](../../guide/src/stdlib/tasks.md#cancellation-and-cancellationerrore).

```finch
import http
import process
import tasks

func run(_ router: http.Router) -> Result<Void, process.SignalError<http.HttpError>> {
    return process.withSignalCancel([.interrupt, .terminate]) { stop in
        let server = http.Server.bind("127.0.0.1:8080", maxInFlight: 64)?
        return server.serve(router, until: stop)
    }
}
```

On the first registered signal, cancel the token once. Let the
application decide what to finish. In the archiver, stop admitting
URLs, drain or discard unfinished downloads and flush the final
batch of completed rows outside the cancelled work. A failed SQLite
write still fails the command.

Register and remove listeners for the duration of the call. Have
the runtime notify tasks through its event loop. Run user code on
ordinary tasks. Report signal registration failures separately from
errors returned by the body. Test overlapping listeners, repeated
interrupts, an idle server and shutdown during a database write.

## Work with files and records

### Paths and directory searches

*Today.* [`io.joinPath`](../../stdlib/io/path_and_addr.finch),
[`fs.walk`](../../stdlib/fs/fs.finch) and
[`fs.glob`](../../stdlib/fs/fs.finch) already exist. Their
`fs.walkIn` and `fs.globIn` variants accept a filesystem, so the following
test needs no files on disk.

```finch
import fs
import io

func main() -> Result<Void, fs.FsError> {
    let files = fs.MemFs.empty()
    files.createDirAll("/archive/pages")?
    let path = io.joinPath("/archive/pages", "index.html")
    files.writeString(path, "Hello")?
    let matches = fs.globIn(files, root: "/archive", pattern: "pages/*.html")?
    precondition(matches.count == 1)
    print(matches[0])
    return .ok(())
}
```

This prints `/archive/pages/index.html`. **Regression case.** Use
`archive` instead of `/archive` throughout. In both native builds
`walkIn` still returned absolute paths for the in-memory filesystem,
but `globIn` found zero matches. Both backends now normalize the root and
entries before calculating the relative path. The regression covers
both spellings.

Use [`path`](0009-paths.md) for splitting and joining strings.
The filename `v1.2/app.min.js` has directory `v1.2`, stem `app.min`
and extension `.js`. That distinction keeps the archiver from
[putting a query hash in the directory name](0009-paths.md#what-went-wrong-in-the-archiver).

Use [`fs.Root`](0005-files-and-directories.md#writing-under-one-directory)
to open files under a directory. The root receives the unmodified
relative name so it can reject absolute paths, parent traversal
and links at the filesystem boundary.

```finch
import fs

func savePage(_ root: fs.Root, name: String, contents: [UInt8]) -> Result<Void, fs.FsError> {
    return root.atomicWriteBytes(name, contents, createParents: true)
}
```

The [filesystem RFC](0005-files-and-directories.md) also covers preserving
the source on a same-file copy, tree copies, moves, disk space,
incremental traversal and scoped byte writers. Use the
[process RFC](0010-processes.md) for launching a tool in a directory,
keeping pipeline failures visible and bounding captured output.

### CSV under the names already in the guide

**Implemented.** [CSV records](../../guide/src/stdlib/codecs.md#csv-records)
documents `encoding.parseCsv`, `encoding.formatCsv` and the incremental
`CsvParser`. The same parser accepts text or byte chunks.

A comma or line break inside a quoted field belongs to
the field. Empty fields and embedded quotes must survive a round trip.

```finch
import encoding

func main() -> Result<Void, encoding.EncodingError> {
    let rows = [
        ["name", "note"],
        ["Finch, Inc.", "one\r\ntwo"],
        ["", "said \"hello\""]
    ]
    let text = encoding.formatCsv(rows)?
    let decoded = encoding.parseCsv(text)?
    precondition(decoded == rows)
    precondition(encoding.parseCsv("\"unfinished").isErr)
    return .ok(())
}
```

Follow [RFC 4180’s quoting rules](https://www.rfc-editor.org/rfc/rfc4180.html#section-2).
Write CRLF between records. Accept CRLF or LF on input. Preserve
spaces and treat the first row as data. Require a consistent, positive
field count for nonempty input. Report the record and field of an
unclosed quote or width mismatch. Reuse the parser for incremental
reads so a record can span chunks without collecting the whole file.

### Tar and zip

**Implemented.** [Tar and ZIP Archives](../../guide/src/stdlib/archives.md)
covers sequential ustar and seekable ZIP32 readers, streaming writers
and `archive.extract`. Readers expose metadata before extraction.
Stored and deflated entries use bounded byte transfers. Extraction
applies count and expanded-size limits under an open `fs.Root`.
Only regular files and directories are accepted. Unsafe paths, links,
conflicts, bad checksums and incomplete input discard the staged tree
and report the failed entry.

### Keep a watch open between reads

Opening a new OS registration on every poll loses changes made while
the application handles the previous batch. In the original reproducer
a write changed the file but neither poll reported the change.

[`watch.withSubscription`](../../guide/src/stdlib/fs-and-process.md#file-watching-import-watch)
registers before entering the body and stays active between reads. The
[file watcher example](../../examples/watch_changes.finch) appends text
before the first poll. `watch.batches` gives each traversal a fresh
registration. A failed registration yields one error. Overflow yields
`.rescan` so callers can reload current state. Tests cover a write
between reads, renames, removal, cancellation, overflow and early exit.

## Make ordinary data tasks easier

### Count matching elements

[`collections.count`](../../stdlib/core/collections.finch) visits its source
once and keeps a single counter. The predicate receives `S.Item` for any
`S: Iterable`. It can also consume the remaining items in a saved iterator.

```finch
import collections

func main() {
    let statuses = [200, 404, 503, 200]
    precondition(collections.count(statuses, where: { code in code >= 400 }) == 2)
    let rest = statuses.iter()
    precondition(rest.next() == .some(200))
    precondition(collections.count(rest, where: { code in code == 200 }) == 1)
    precondition(rest.next() == nil)
}
```

### Collect results with existing functions

*Today.* The [manifest loop](../../examples/web_archiver/src/crawler.finch)
can use `collections.collectResults(batch)?` and append the resulting
rows to the manifest in one call. A stream of results already has
[`streams.collectFallibleStream`](../../stdlib/streams/streams.finch).
The first error ends collection and leaves the loop to drain any
producers.

```finch
import collections
import streams

func main() {
    let batch: [Result<String, String>] = [.ok("a"), .ok("b")]
    let queue: [Result<String, String>] = [.ok("a"), .err("disk full"), .ok("c")]
    precondition(collections.collectResults(batch) == .ok(["a", "b"]))
    precondition(streams.collectFallibleStream(queue.stream()) == .err("disk full"))
}
```

Keep these operations. Adding `tryCollect()` would give the same job
a second name. For a large archive, keep the per-batch limit so the
database can make progress while more pages arrive.

### Repeatable sampling and identifiers

[`math`](../../guide/src/stdlib/primitives-and-math.md) already exists.
[`crypto`](../../stdlib/crypto/crypto.finch) already supplies
OS randomness, including `randomBytes`, `randomInt`, `randomU64`
and `randomHex`. Tests need a way to reproduce the same choices.

Give each task its own [seeded generator](0011-random.md).
Equal seeds and the same calls give equal results on every target.
Use the named algorithm when saving a replay for later.

```finch
import random

func main() -> Result<Void, RandomError> {
    let a = Rng.seeded(UInt64(41))
    let b = Rng.seeded(UInt64(41))
    let pages = ["index", "guide", "api"]
    let first = a.choice(pages)?
    precondition(first == b.choice(pages)?)
    precondition(a.shuffled(pages) == b.shuffled(pages))
    precondition(pages == ["index", "guide", "api"])
    return .ok(())
}
```

An empty population gives `.err(.emptyPopulation)`. Give parallel
tests separate generators so scheduling cannot alter their choices.
Keep security-sensitive randomness in `crypto`.

`uuid.Uuid` supports parsing, canonical text, equality and
hashing. `v4()` draws random bits from the OS. `v7()` places a Unix
millisecond timestamp first and uses random bits for the variable
remainder. Both can fail if the OS source fails. Check the version
and variant fields against [RFC 9562](https://www.rfc-editor.org/rfc/rfc9562.html#section-5.7).
Do not promise generation order within one millisecond or across a
clock rollback.

## Verifying the changes

The [telemetry example](../../examples/http_json_microservice.finch) and
[archiver tests](../../examples/web_archiver) exercise the APIs together.

| Question | Acceptance check |
| --- | --- |
| Can the application leave HTTP framing to Finch? | Run the telemetry service on a loopback port. Preserve its JSON and SQLite results. Verify routing, method errors, request limits and shutdown with a blocked accept. |
| Does the archiver actually stream? | Compare raw bytes, decompressed bytes and digest with the current implementation. Verify bounded buffering and cleanup on oversize input, disconnects, a full disk and cancellation. |
| Are tests easier to diagnose? | A side-effecting operand executes once. A filtered rerun executes only the selected case. Parallel and serial runs identify the same failures. |
| Can deadlines and trace IDs leak? | Run two requests on one worker, then repeat across workers. Check nested timeouts, cancellation, scope restoration and an unrelated sibling. |
| Do the file APIs agree? | Run the same absolute and relative glob fixtures against `MemFs` and a temporary directory. Check CSV across chunk boundaries and archive cleanup after errors. |
| Are data operations reproducible? | Use fixed seeds and UUID test vectors. Check empty collections, an error before the final item and input arrays unchanged by sampling. |

[Kani and Miri checks](../kani-regressions.md) cover the runtime helpers.
The [guide](../../guide/src/SUMMARY.md) contains the current API signatures
and executable examples.

### Scope of this RFC

The audit also raised questions about database connection ownership,
reference counts inside locks, Rust handle safety and compiler
diagnostics. Track those separately. A shareable database pool still
needs to give one task exclusive use of a checked-out transaction.
Routing cannot establish that guarantee for a driver.

The [f-string RFC](0004-f-strings.md) covers the audit’s request for
shorter padding, number formatting and debug output. Tuple patterns,
discarded `par let` bindings and parameter defaults remain separate
language questions.

### Run the examples

```sh
finch doctest docs/rfcs/0014-standard-library-gaps.md --run
finch doctest docs/rfcs/0014-standard-library-gaps.md --run --release
finchc test stdlib/watch/watch.finch
finchc test stdlib/encoding/encoding.finch
```

The examples run without a live web service. The test runner executes
each `@Test(arguments:)` row independently.
