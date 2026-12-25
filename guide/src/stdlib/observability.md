# Structured Logging & Distributed Tracing (`log`, `trace`)

[API reference](../api/index.md) · [`log`](../api/log.md) · [`trace`](../api/trace.md)

Use `log` to record individual events and `trace` to measure a sequence
of operations. A logger sends records to a sink. A tracer sends completed
spans to an exporter. Both can keep results in memory during tests.

## Measuring elapsed time

`log.Instant.now()` and `trace.Instant.now()` read the same monotonic
clock. The first observation starts a clock specific to this process.
Values count whole microseconds. Two nearby readings can be equal.
Use the log record’s `sequence` to order entries from the same logger.

```finch
import log
import tasks
import time
import trace

func main() {
    let (logger, sink) = log.memoryLogger(target: "worker")
    let (tracer, exporter) = trace.inMemoryTracer(serviceName: "worker")
    tracer.withSpan(name: "poll") { span in
        logger.info("waiting")
        tasks.sleep(time.Duration.milliseconds(8))
        span.addEvent("resumed")
        logger.info("ready")
    }
    let records = sink.records()
    let completed = exporter.spans()[0]
    precondition(records[1].sequence > records[0].sequence)
    precondition(records[1].elapsedMicros > records[0].elapsedMicros)
    precondition(completed.durationMicros >= completed.events[0].offsetMicros)
}
```

A record’s `elapsedMicros` starts at logger creation. A span’s
`startMicros` uses the process clock directly. Each event’s
`offsetMicros` starts at the beginning of its span. These intervals
include time the task spent waiting. Use [`datetime.Instant`](time.md)
when you need a calendar timestamp.

## Structured Logging (`import log`)

A `Logger<S: LogSink>` checks the severity level, builds a `LogRecord` and sends it to its sink.

| API | Description |
| :--- | :--- |
| `Level` | `.trace`, `.debug`, `.info`, `.warn`, `.error` (`Level.parse(_:)`, ordered comparison). |
| `Attr` | Typed attributes, including `Attr.str`, `.int`, `.bool`, `.float`, `.list` and `.null`. `Attr.secret` hides its value. |
| `LogSink: Send` | Use `ConsoleSink<F>` for formatted lines or `MemorySink` to capture records in a test. `LevelFilterSink<S>` can discard less severe entries. `makeRedactingSink(_:keys:)` hides the keys you list. |
| `makeLogger(sink:target:)` | Creates a structured logger with `.trace`, `.debug`, `.info`, `.warn`, `.error`, and `.withTarget`, `.withAttrs`, `.withAttr`, `.withAttrs(from:)`, `.withMinLevel` child scoping. |
| Convenience aliases & factories | `TextLogger`, `JsonLogger`, `MemoryLogger`, plus `consoleLogger`, `jsonLogger` and `memoryLogger`. |

```finch
import log

func main() {
    let (base, sink) = log.memoryLogger(target: "server")
    let logger = base.withAttr(log.Attr.str("env", "dev"))
    logger.info("listening")
    precondition(sink.count() == 1)
    let line = log.TextFormatter.compact().format(sink.records()[0])
    precondition(line == "INFO [server] listening env=dev")
}
```

---

### Keep a value secret

Log values are printed unless you mark them. Use `Attr.secret` for one
attribute. It drops the value and keeps the key, so no sink, formatter or test
can read it. It accepts any type.

```finch
import log

func main() {
    let (logger, sink) = log.memoryLogger(target: "auth")
    let token = "tok_9f2c"
    logger.info("signed in", attrs: [
        log.Attr.str("user", "wren"),
        log.Attr.secret("token", token),
    ])
    let record = sink.records()[0]
    precondition(record.attrs[1].value == .redacted)
    let line = log.TextFormatter.compact().format(record)
    precondition(line == "INFO [auth] signed in user=wren token=[REDACTED]")
}
```

**If you forget the mark, the secret is written.** Nothing warns you. Wrap a
password or an API key in `mem.Secret` where it enters the program, so one
mark covers every later use:

```finch
import json
import mem

struct Login: Decode, Debug {
    let user: String
    let password: mem.Secret<String>
}

func main() {
    let read: Result<Login, JsonError> = json.decode(#"{"user":"wren","password":"hunter2"}"#)
    guard case let .ok(login) = read else {
        precondition(false)
        return
    }
    precondition(f"{login!r}" == "Login(user: \"wren\", password: [REDACTED])")
    precondition(login.password.expose() == "hunter2")
}
```

A `Secret` has no text form. Printing it, encoding it as JSON or comparing it
with `==` does not compile. Call `expose()` where the real value is needed.

```finch,compile_fail
import mem

func main() {
    let token = mem.Secret("tok_9f2c")
    print(f"token {token}")
}
```

**Reject** with `E0398`: *f-string expression of type `Secret<String>`
requires `Display`*.

- Message text, targets and span names are printed as written. A plain
  `String` in `f"token {token}"` is not protected.
- A mark belongs to a value, not to its key. Another attribute with the same
  key and no mark is printed.
- `log.makeRedactingSink(sink, keys: ["ssn"])` hides attributes written by code
  you cannot change. It matches whole names, ignoring case, and has no
  built-in list.
- An HTTP header given as a `mem.Secret` is [hidden in debug output](tls-and-http.md#hide-a-header-from-debug-output).
- `Secret` does not wipe memory. [`mem.SecretBytes`](binary-and-bignum.md#wipe-a-secret-from-memory) does.
- To match lines about one hidden value, log a keyed hash from `hash.hmacSha256Hex`.
  An unkeyed hash of a guessable value can be reversed by trying them all.

### Inheriting attributes across tasks

`logger.withContext(key)` derives a logger that reads a
[task-scoped key](tasks.md#task-scoped-values) each time it emits a record.
The attributes appear after the logger's base attributes and before the
event's own attributes. The same logger can serve independent requests.

```finch
import log
import tasks

func main() {
    let key = tasks.Scoped<[log.Attr]>(default: [])
    let (base, sink) = log.memoryLogger(target: "requests")
    let logger = base.withContext(key)
    let id = log.Attr.str("trace_id", "request-7")
    key.withValue([id]) {
        par let work = logger.info("inside")
        let _ = work
    }
    logger.info("outside")
    assert(sink.records()[0].attrs == [id])
    assert(sink.records()[1].attrs.isEmpty)
}
```

### Adding the trace ID to every record

`logger.withAttrs(from:)` derives a logger that calls a closure for each
record. The closure runs in the task that logs and after the level check.
Its attributes come last. If the record already has an attribute with the
same key, that one stays. `trace.traceAttrs` turns a span context into the
attribute `trace_id`, or into nothing outside a span:

```finch
import log
import trace

func main() {
    let (tracer, _) = trace.inMemoryTracer(serviceName: "shop")
    let (base, sink) = log.memoryLogger(target: "shop")
    let logger = base.withAttrs(from: { trace.traceAttrs(tracer.currentContext()) })
    tracer.withSpan(name: "checkout") { span in
        logger.info("paid")
        let id = log.Attr.str("trace_id", span.context.traceId.toHex())
        assert(sink.records()[0].attrs == [id])
    }
    logger.info("idle")
    assert(sink.records()[1].attrs.isEmpty)
}
```

A program that parses `traceparent` itself can keep the context in its own
`tasks.Scoped<trace.SpanContext?>` and read `key.value()` in the closure.
To send the header with each request, see
[a header that differs for each request](tls-and-http.md#a-header-that-differs-for-each-request).

### One record per line

`TextFormatter` writes control characters in a message, target or key as
escapes such as `\n`. Text from a user cannot start a line that looks like
another record. The JSON formatter escapes them too.

### Writing JSON attributes

`log.JsonLogFormatter` and `trace.JsonLinesExporter` keep the precision of
finite floating-point attributes. They write `null` for NaN or infinity.
Keys appear in the order they first appeared. The last value for a repeated
key wins, so an event can override a default without producing duplicate
JSON keys. This applies separately to each record, span and span event.
The original records and the text formatter keep every attribute.

```finch
import json
import log

struct Sample: Decode {
    let attrs: [String: Float64]
}

func main() {
    let (base, sink) = log.memoryLogger(target: "sensor")
    let logger = base.withAttr(log.Attr.float("rate", 1.0))
    logger.info("sample", attrs: [log.Attr.float("rate", 1e-8)])
    let record = sink.records()[0]
    precondition(record.attrs.count == 2)
    let line = log.JsonLogFormatter.compact().format(record)
    let decoded: Result<Sample, JsonError> = json.decode(line, ignoringUnknownKeys: true)
    guard case let .ok(sample) = decoded else {
        precondition(false)
        return
    }
    precondition(sample.attrs["rate"] == .some(1e-8))
}
```

## W3C Distributed Tracing (`import trace`)

`tracer.currentContext()` returns the innermost active span context for
that tracer, or `nil` outside a span. Calls to `withSpan` and
`withFallibleSpan` inherit this parent when the `parent:` argument is
omitted. Pass `parent: nil` for an independent root, or supply a remote
context parsed from the incoming header.

An `ActiveSpan` accepts events and attributes inside the callback. A sampled span becomes a `CompletedSpan` that the tracer sends to a `SpanExporter`. Use `SpanContext` to propagate the W3C `traceparent` header.

`trace.TraceAttr.secret` hides a span or event attribute in the same way as
`log.Attr.secret`. `withFallibleSpan` exports the text of a returned error.
Call `setStatus(.error(...))` in the body to export a safe message instead.

```finch
import trace

enum LoginError: Debug { case rejected(String) }

impl Display for LoginError {
    func description() -> String {
        match self { case let .rejected(token) => f"rejected {token}" }
    }
}

func main() {
    let (tracer, output) = trace.inMemoryTracer(serviceName: "auth")
    let result: Result<Int, LoginError> = tracer.withFallibleSpan(name: "login") { span in
        span.addAttr(trace.TraceAttr.secret("token", "tok_1"))
        span.setStatus(.error("login failed"))
        return .err(.rejected("tok_1"))
    }
    precondition(result.isErr)
    let span = output.spans()[0]
    precondition(span.status == .error("login failed"))
    precondition(span.attrs[0].description() == "token=[REDACTED]")
}
```

Each tracer seeds its IDs from the operating system, so separate processes do
not repeat them.

| API | Description |
| :--- | :--- |
| `TraceId` / `SpanId` | 128-bit and 64-bit hex identifiers (`parseHex`, `toHex`, rejects all-zero invalid IDs). |
| `SpanContext.parseTraceparent(_:)` / `.toTraceparent()` | Strict W3C `00-<trace-id>-<span-id>-<flags>` parsing and formatting. |
| `traceAttrs(_:)` | The attribute `trace_id` for a log record. Empty for `nil`. |
| `Tracer` / `InMemoryExporter` | Hierarchical parent-child span recording, attributes, events, and status codes. |
| Convenience aliases & factories | `MemoryTracer`, `JsonLinesTracer`, `NoopTracer`, plus `inMemoryTracer(serviceName:)`, `jsonLinesTracer(serviceName:)`, and `noopTracer(serviceName:)`. |

```finch
import trace

func propagateHeader(_ header: String) -> Result<String, trace.TraceError> {
    let ctx = trace.SpanContext.parseTraceparent(header)?
    return .ok(ctx.toTraceparent())
}

func recordSampleSpan() -> Int {
    let (tracer, spans) = trace.inMemoryTracer(serviceName: "api")
    tracer.withSpan(name: "health") { _ in }
    return spans.count()
}
```
