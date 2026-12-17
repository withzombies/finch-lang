# Composing types

A wrapper can change the interface, add behavior or control access.
Follow the call through [Adapter](#adapter), [Decorator](#decorator)
and [Proxy](#proxy) to see which guarantee each one makes. Finch
requires [explicit forwarding](conformance.md#explicit-method-forwarding).
Adding a public method to a dependency leaves the wrapper's public
interface unchanged.

## Adapter

Give an imported Rust clock the units expected by a Finch application.

```finch
trait Clock {
    func milliseconds() -> Int
}

struct ClockAdapter {
    let native: NativeClock
}

impl Clock for ClockAdapter {
    func milliseconds() -> Int { self.native.micros() / 1000 }
}
```

A reading of 2500 microseconds becomes 2 milliseconds. Assume a
nonnegative clock and integer truncation. Keep the ABI and blocking
policy in the [Rust wrapper](interop.md). Only the local adapter
needs to know the application's choice of units. A [local wrapper](conformance.md#a-foreign-trait-and-a-foreign-type)
can implement `Clock` even if both the trait and the native type
come from other packages.

## Bridge

Let report layouts vary independently of the destination.

```finch
trait Output {
    func write(_ text: String) -> Result<Void, WriteError>
}

struct Summary<O: Output> {
    let output: O
}

impl<O: Output> Summary<O> {
    func render(_ report: Report) -> Result<Void, WriteError> {
        self.output.write(report.title)
    }
}
```

A summary and a detailed layout can each use a console or a test
recorder. Adding a third layout requires no changes to either
destination. The generic parameter keeps the concrete output type
known to the caller. Use an [erased receiver](traits.md#where-the-concrete-type-lives)
when one field needs to hold different output types at runtime.

## Composite

Treat a single expense and a group uniformly.

```finch
enum Expense {
    case charge(Int)
    case group([Expense])
}

func total(_ item: Expense) -> Int {
    return match item {
        case let .charge(n) => n
        case let .group(items) => sum(items.map { child in total(child) })
    }
}
```

Assume `sum([])` is zero. Two charges of 2 and 3 total 5 even when
nested. Array storage breaks the recursive layout. A direct payload
of the enclosing type would need indirection. Limit depth or use an
explicit worklist for untrusted trees on small green-thread stacks.

## Decorator

Count writes while keeping the output interface unchanged.

```finch
class CountingOutput {
    let inner: any Output
    var writes: Int
}

impl Output for CountingOutput {
    func write(_ text: String) -> Result<Void, WriteError> {
        self.inner.write(text)?
        self.writes += 1
        return .ok(())
    }
}

let counted = CountingOutput(inner: console, writes: 0)
let summary = Summary(output: counted)
```

Use the [Bridge](#bridge) example's `Output` and `Summary`. Render
twice with the second write failing. Expect the second error at
the caller and `counted.writes` equal to 1. The counter records
successful returns. A destination may have written partial data
before reporting failure.

Copies of the summary refer to the same counter. **Reject** sharing
that class with a parallel worker even if the inner output is
shareable. For a process-wide count, use a shareable destination
and an [atomic counter](state.md#what-should-atomic-addition-return)
in a struct.

## Facade

Let callers load a report without coordinating parsing and lookup.

```finch
pub func loadReport(_ text: String) -> Result<Report, ReportError> {
    let id = parseID(text)?
    let rows = lookupRows(for: id)?
    return .ok(render(rows))
}
```

Both fallible helpers use `ReportError`. A parse failure skips lookup.
If storage returns its own error type, translate it with
[`mapError`](errors.md#result-methods) before using `?`. Keeping
that translation in the facade protects callers from changes to the
storage library.

## Flyweight

Keep a large glyph shape separate from the position of each instance.

```finch
struct Glyph {
    let outline: [Point]
    let x: Int
}

let first = Glyph(outline: font.outline("A"), x: 0)
let second = first.copy(x: 12)
```

The outlines can share an array buffer. The two positions are
independent. For repeated lookups, let a bounded cache own the
outlines. Check allocation counts before adding a global intern table.

## Proxy

Protect the report store with an availability check.

```finch
trait Reports {
    func load(_ id: Int) -> Result<Report, StoreError>
}

struct OnlineReports {
    let network: Network
    let remote: any Reports
}

impl Reports for OnlineReports {
    func load(_ id: Int) -> Result<Report, StoreError> {
        if !self.network.available() { return .err(.offline) }
        return self.remote.load(id)
    }
}
```

An offline request never calls the real store. The actual load can
still fail after a successful check. Its error remains visible.
