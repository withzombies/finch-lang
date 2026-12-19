# Structured Logging & Distributed Tracing (`log`, `trace`)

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

`log` separates log production (`Logger<S: LogSink>`, `Level`, `LogField`, `LogRecord`) from output formatting and delivery (`LogSink: Send`):

| API | Description |
| :--- | :--- |
| `Level` | `.trace`, `.debug`, `.info`, `.warn`, `.error` (`Level.parse(_:)`, ordered comparison). |
| `LogField` | Typed key-value attributes (`LogField.str`, `.int`, `.bool`, `.float`). |
| `LogSink: Send` | Pluggable sink trait implemented by `TextConsoleSink`, `JsonConsoleSink`, `MemorySink` (thread-safe test capture), and `FilteringSink<Inner>`. |
| `makeLogger(sink:target:)` | Creates a structured logger with `.trace`, `.debug`, `.info`, `.warn`, `.error`, and `.withTarget`, `.withAttrs`, `.withAttr`, `.withMinLevel` child scoping. |
| Convenience aliases & factories | `TextLogger`, `JsonLogger`, `MemoryLogger`, `AuditedConsoleLogger<F>`, plus `consoleLogger`, `jsonLogger`, `memoryLogger`, and `auditedLogger(formatter:target:minLevel:)`. |

```finch
import log

func logStartup() -> Int {
    let pair = log.memoryLogger(target: "server")
    let logger: log.MemoryLogger = pair.0.withAttrs([log.Attr.str("env", "dev")])
    logger.info("listening")
    return pair.1.count()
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

## W3C Distributed Tracing (`import trace`)

`tracer.currentContext()` returns the innermost active span context for
that tracer, or `nil` outside a span. Calls to `withSpan` and
`withFallibleSpan` inherit this parent when the `parent:` argument is
omitted. Pass `parent: nil` for an independent root, or supply a remote
context parsed from the incoming header.

`trace` implements **W3C Trace Context** (`traceparent` / `tracestate` headers), `TraceId`, `SpanId`, `SpanContext`, `Span`, `SpanExporter: Send` (`MemorySpanExporter`), and `Tracer<E: SpanExporter>`:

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
    let pair = trace.inMemoryTracer(serviceName: "api")
    pair.0.withSpan(name: "health") { _ in }
    return pair.1.count()
}
```
