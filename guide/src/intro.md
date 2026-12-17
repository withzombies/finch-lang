![Finch](images/finch-banner.svg)

# Welcome to Finch

**The Finch Programming Language** is the official guide and standard library reference for writing fast, readable, concurrent native applications and libraries in Finch.

Finch is designed around a straightforward promise: concurrent native software should feel as calm and expressive to write as single-threaded code, without giving up safety, determinism, or single-binary deployment.

## Why Finch?

- **Lightweight green threads without function coloring.** Any ordinary function can wait on files, sockets, timers, or locks. There is no `async` or `await` to thread through your call stack. The runtime schedules thousands of green threads across a pool of OS threads automatically.
- **Structured concurrency with `par let` and `withScope`.** Overlap independent calls by adding `par` in front of `let`, or spawn dynamic children inside a `withScope` block. When one branch fails with `?`, sibling tasks are cancelled and drained before the function returns.
- **Value types with synthesized `.copy(...)`.** Structs, strings, arrays, dictionaries, and sets have value semantics and copy-on-write storage. Updating a struct means creating a replacement with the compiler-supplied `.copy(...)` method, keeping data flow obvious and safe to share.
- **Deterministic ARC without garbage-collection pauses.** Memory is managed with Automatic Reference Counting (ARC). Objects are released as soon as their last strong reference leaves scope, with no tracing stop-the-world collector and no manual lifetime annotations.
- **Compile-time data-race freedom.** The compiler tracks which values are safe to share across tasks (`Send`) and which class instances stay confined to a single task. Exclusive ownership transfers use `sending`, and unsafe sharing is rejected before your program ever runs.
- **Single native executable.** Finch compiles ahead of time to native machine code linked with its runtime, producing a self-contained binary you can copy and run anywhere on the target platform.

> **Platform note:** Finch's toolchain (`finch`, `finchc`, `finch-lsp`), standard library, and native runtime are currently implemented and verified on **macOS arm64** (`aarch64-apple-darwin`), with Linux arm64 and Linux x86-64 targets planned.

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
        case let .ok(total) => print("Paris total: \(total)")
        case let .err(.noFlight(c)) => print("No flight to \(c)")
        case let .err(.noHotel(c)) => print("No hotel in \(c)")
    }
}
```

Even in these few lines, several Finch idioms stand out:

1. **Ordered argument labels** (`quote(for: paris)`, `Trip(city: "Rome", nights: 3)`) make call sites read like clear prose.
2. **Synthesized `.copy(...)`** (`rome.copy(city: "Paris")`) creates an updated `Trip` while leaving `rome` unchanged.
3. **Explicit typed errors** (`Result<Int, CostError>` and postfix `?`) keep failure visible in the type system without `try`, `catch`, or `throws`.
4. **Structured parallelism** (`par let`) overlaps `flight(trip)` and `hotel(trip)` on green threads; if either fails through `?`, the other is cancelled and drained before `quote(for:)` returns.

## How to use this book

This book is organized into six parts that build from your first project to real networked services, followed by the complete standard library reference:

- **Part I: Getting Started** walks through installing the toolchain, creating a project with `finch new`, running your first program, and mapping mental models if you are [Coming from Swift, Go, Ruby, or Python](coming-from.md).
- **Part II: Language Fundamentals** covers variables, types, control flow, functions, argument labels, closures, structs, classes, enums, optionals, pattern matching, and `Result` error handling.
- **Part III: Structuring Programs** explores UTF-8 strings, copy-on-write collections, traits, generics, existentials, modules, packages, and multi-crate workspaces.
- **Part IV: Concurrency, State & Cleanup** teaches green threads, `par let`, `withScope`, task isolation, `sending` transfers, `scoped` cleanup, actors (`Service`), value-owning `Mutex`es, `sync.withLocks`, and streams.
- **Part V: I/O, Serialization & Tooling** puts everything together with files, non-blocking TCP networking, strict JSON codecs, Rust crate imports, testing, formatting, and editor setup.
- **Part VI: [Standard Library Reference](stdlib/intro.md)** documents every prelude function, core type, trait, and standard library module (`tasks`, `sync`, `streams`, `io`, `time`, `math`, `strings`, `collections`, `Json`, `Tiny`, `codec`) with full signatures, `Send` / `onExit` contracts, and examples.

Ready to write your first Finch program? Continue to [Installing & Your First Finch Project](getting-started.md), compare idioms in [Coming from Swift, Go, Ruby, or Python](coming-from.md), or jump straight to the [Standard Library Overview](stdlib/intro.md) if you are looking up an API.
