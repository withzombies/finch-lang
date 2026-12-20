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
import trace

func main() {
    let (logger, sink) = log.memoryLogger(target: "worker")
    let (tracer, exporter) = trace.inMemoryTracer(serviceName: "worker")
    tracer.withSpan(name: "poll") { span in
        logger.info("waiting")
        tasks.sleep(milliseconds: 8)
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
| `Attr` | Typed attributes, including `Attr.str`, `.int`, `.bool`, `.float`, `.list` and `.null`. |
| `LogSink: Send` | Use `ConsoleSink<F>` for formatted lines or `MemorySink` to capture records in a test. `LevelFilterSink<S>` can discard less severe entries. |
| `makeLogger(sink:target:)` | Creates a structured logger with `.trace`, `.debug`, `.info`, `.warn`, `.error`, and `.withTarget`, `.withAttrs`, `.withAttr`, `.withMinLevel` child scoping. |
| Convenience aliases & factories | `TextLogger`, `JsonLogger`, `MemoryLogger`, `AuditedConsoleLogger<F>`, plus `consoleLogger`, `jsonLogger`, `memoryLogger`, and `auditedLogger(formatter:target:minLevel:)`. |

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

| API | Description |
| :--- | :--- |
| `TraceId` / `SpanId` | 128-bit and 64-bit hex identifiers (`parseHex`, `toHex`, rejects all-zero invalid IDs). |
| `SpanContext.parseTraceparent(_:)` / `.toTraceparent()` | Strict W3C `00-<trace-id>-<span-id>-<flags>` parsing and formatting. |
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
