![Finch](images/finch-banner.svg)

# Welcome to Finch

**The Finch Programming Language** is the official guide and standard library reference for writing fast, readable, concurrent native applications and libraries in Finch.

Finch is designed around a straightforward promise: concurrent native software should feel as calm and expressive to write as single-threaded code, without giving up safety, determinism, or single-binary deployment.

## Why Finch?

- **Lightweight green threads without function coloring.** Any ordinary function can wait on files, sockets, timers, or locks. There is no `async` or `await` to thread through your call stack. The runtime schedules thousands of green threads across a pool of OS threads automatically.
- **Structured concurrency & TBB-inspired pipelines.** Overlap independent calls with `par let`, spawn dynamic children in `withScope`, or chain `tasks.withPool(limit:)`, `streams.worklist(seeds:, dedupBy:)`, `.tryParMap`, and `.batched` over one shared worker quota with downstream-first priority and deadlock-free inline fallback. When one branch fails with `?`, sibling tasks are cancelled and drained before the function returns.
- **Value types with synthesized `.copy(...)` and codecs.** Structs, strings, arrays, dictionaries, and sets have value semantics and copy-on-write storage. Updating a struct uses the compiler-supplied `.copy(...)` method, and adding `: Encode, Decode` synthesizes strict JSON and `snake_case` SQL codecs (including `[T]`, `[String: V]`, and `Float64`) with zero macros or reflection.
- **Values, references and actors.** A `struct` has value semantics. A `class` has identity. An [`actor`](actors-locks-and-cleanup.md) also has identity and runs one request at a time. Automatic reference counting tracks object lifetime.
- **Checked transfers.** The compiler derives `Send` when references can be shared safely. [`move`](isolation-and-sending.md) transfers exclusive ownership at a call site. Ordinary helpers keep their familiar signatures.
- **Batteries included.** Route an HTTP request, stream a file, resolve a hostname or run a pipeline with the [standard library](stdlib/intro.md). Try [f-strings](strings-and-collections.md) for formatted output and [table-driven tests](testing-formatting-and-editors.md) for boundary cases.
- **Single native executable.** Finch compiles ahead of time to native machine code linked with its runtime, producing a self-contained binary you can copy and run anywhere on the target platform.

> Finch targets macOS arm64, Linux arm64 and Linux x64. See
> [installing a tested toolchain](getting-started.md#installing-a-tested-toolchain)
> for prebuilt packages and native linker requirements.

## A 20-line concurrent tour

Here is a complete Finch program that models a trip as an immutable value, copies it with a single changed field, and fetches flight and hotel prices concurrently:

```finch
struct Trip {
    let city: String
    let nights: Int
}

enum CostError: Equatable, Debug {
    case noFlight(String)
    case noHotel(String)
}

# func flight(_ trip: Trip) -> Result<Int, CostError> { .ok(320) }
# func hotel(_ trip: Trip) -> Result<Int, CostError> { .ok(180 * trip.nights) }
func quote(for trip: Trip) -> Result<Int, CostError> {
    par let air = flight(trip)?
    par let room = hotel(trip)?
    return .ok(air + room)
}

func main() {
    let rome = Trip(city: "Rome", nights: 3)
    let paris = rome.copy(city: "Paris")
    match quote(for: paris) {
        case let .ok(total) => print(f"Paris total: {total}")
        case let .err(.noFlight(c)) => print(f"No flight to {c}")
        case let .err(.noHotel(c)) => print(f"No hotel in {c}")
    }
}
```

Even in these few lines, several Finch idioms stand out:

1. **Ordered argument labels** (`quote(for: paris)`, `Trip(city: "Rome", nights: 3)`) make call sites read like clear prose.
2. **Synthesized `.copy(...)`** (`rome.copy(city: "Paris")`) creates an updated `Trip` while leaving `rome` unchanged.
3. **Explicit typed errors** (`Result<Int, CostError>` and postfix `?`) keep failure visible in the type system without `try`, `catch`, or `throws`.
4. **Structured parallelism** (`par let`) overlaps `flight(trip)` and `hotel(trip)` on green threads; if either fails through `?`, the other is cancelled and drained before `quote(for:)` returns.

## How to use this book

Start with a small program and follow it through the language, libraries and tools. The last part walks through projects that use them together.

- **Part I: Getting Started** walks through installing the toolchain, creating a project with `finch new`, running your first program, and mapping mental models if you are [Coming from Swift, Go, Ruby, or Python](coming-from.md). For a technical overview of the type system, heap isolation, cycle collection, linked stacks and Rust futures, see [Finch for language implementers](for-language-implementers.md).
- **Part II: Language Fundamentals** covers variables, types, control flow, functions, argument labels, closures, [structs, classes and actors](choosing-a-type.md), enums, optionals, pattern matching, and `Result` error handling.
- **Part III: Structuring Programs** explores UTF-8 strings, copy-on-write collections, traits, generics, existentials, modules, packages, and multi-crate workspaces.
- **Part IV: Concurrency, State & Cleanup** teaches green threads, `par let`, `withScope`, task isolation, `move` arguments, `scoped` cleanup, actors and scoped services, value-owning `Mutex`es, `sync.withLocks`, and streams.
- **Part V: I/O, Serialization & Tooling** puts everything together with files, non-blocking TCP networking, strict JSON codecs, testing, `finch fmt`, `finch lint` and editor setup.
- **Part VI: Rust Interop** shows how to [import a crate](rust-interop.md), [design a Finch API](rust-libraries.md), [pass values and handles](rust-values.md), [work with callbacks](rust-closures.md), [run Rust futures](rust-futures.md), [use `finch-runtime`](rust-runtime.md) and [call C through Rust](rust-ffi.md).
- **Part VII: Standard Library** has [guides by topic](stdlib/intro.md) and a [searchable API reference](api/index.md) with signatures, examples and links to source.
- **Part VIII: Project Walkthroughs** follows a [website archiver](projects/website-archiver.md) from its first request through the final manifest. Then see how [Finch Agent](projects/finch-agent.md) lets you keep typing while its workers finish in the background.

Ready to write your first Finch program? Continue to [Installing & Your First Finch Project](getting-started.md), compare idioms in [Coming from Swift, Go, Ruby, or Python](coming-from.md), or jump straight to the [Standard Library Overview](stdlib/intro.md) if you are looking up an API.
