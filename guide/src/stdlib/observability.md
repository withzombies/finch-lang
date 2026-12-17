# Structured Logging & Distributed Tracing (`log`, `trace`)

```finch
import log
import trace
```

Finch provides structured, sink-decoupled logging (`log`) and W3C Trace Context distributed tracing (`trace`) with zero global mutable state requirements.

---

## Structured Logging (`import log`)

`log` separates log production (`Logger<S: LogSink>`, `Level`, `LogField`, `LogRecord`) from output formatting and delivery (`LogSink: Send`):

| API | Description |
| :--- | :--- |
| `Level` | `.trace`, `.debug`, `.info`, `.warn`, `.error` (`Level.parse(_:)`, ordered comparison). |
| `LogField` | Typed key-value attributes (`LogField.str`, `.int`, `.bool`, `.float`). |
| `LogSink: Send` | Pluggable sink trait implemented by `TextConsoleSink`, `JsonConsoleSink`, `MemorySink` (thread-safe test capture), and `FilteringSink<Inner>`. |
| `makeLogger(sink:target:)` | Creates a structured logger with `.trace`, `.debug`, `.info`, `.warn`, `.error`, and `.withFields(...)` child scoping. |

```finch
import log

func logStartup() -> Int {
    let sink = log.MemorySink.create()
    let logger = log.makeLogger(sink: sink, target: "server")
    logger.info("listening")
    return sink.count()
}
```

---

## W3C Distributed Tracing (`import trace`)

`trace` implements **W3C Trace Context** (`traceparent` / `tracestate` headers), `TraceId`, `SpanId`, `SpanContext`, `Span`, `SpanExporter: Send` (`MemorySpanExporter`), and `Tracer<E: SpanExporter>`:

| API | Description |
| :--- | :--- |
| `TraceId` / `SpanId` | 128-bit and 64-bit hex identifiers (`parseHex`, `toHex`, rejects all-zero invalid IDs). |
| `SpanContext.parseTraceparent(_:)` / `.toTraceparent()` | Strict W3C `00-<trace-id>-<span-id>-<flags>` parsing and formatting. |
| `Tracer` / `MemorySpanExporter` | Hierarchical parent-child span recording, attributes, events, and status codes. |

```finch
import trace

func propagateHeader(_ header: String) -> Result<String, trace.TraceError> {
    let ctx = trace.SpanContext.parseTraceparent(header)?
    return .ok(ctx.toTraceparent())
}
```
