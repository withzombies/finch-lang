[![Finch](assets/finch/marketing/finch-banner.svg)](book/intro.md)

<p align="center">
  <strong>Concurrent programs that are easy to write and fast to run.</strong>
</p>

<p align="center">
  <a href="book/intro.md"><strong>Designing Finch</strong></a> ·
  <a href="book/SUMMARY.md">Contents</a> ·
  <a href="book/plan.md">Plan</a>
</p>

## Design goals

Finch is a proposed language for native applications. Its design puts
developer ergonomics and runtime performance first.


- **Make concurrency easy.** Change `let` to `par let` to overlap independent
  calls. The enclosing scope handles cancellation and cleanup.
- **Green threads.** Run thousands of lightweight tasks on a pool of OS
  threads. While one task waits for I/O, another can use the same thread.
- **No function coloring.** Any ordinary function can wait for I/O.
  There’s no `async` or `await` to thread through your code.
- **No tracing GC.** Automatic reference counting (ARC) reclaims objects
  when their last strong reference goes away.
- **Simple ownership.** Structs are values. Classes are reference types.
  No lifetime annotations, move-only types, or `Copyable` bounds.
- **Strict static typing.** Declare function signatures. Let the compiler
  infer local types and check every call.
- **Memory safety and data-race freedom.** Check what each task can access
  and reject unsafe sharing at compile time.
- **Native code.** Compile to machine code and ship a single executable
  with the runtime linked in.

**Swift** inspired the syntax and **Erlang** inspired the runtime’s
emphasis on isolated tasks and mailboxes. Finch also borrows green
threads from **Go**, `Result` and `?` from **Rust**, and the convenience
of `copy` with named arguments from **Kotlin**.

**Project status.** The initial compiler (`finchc`), M:N runtime (`finch-rt`),
standard library (`stdlib/`), Rust import bridge (`finch-bindgen`), and native
examples (`examples/`) are implemented and tested on **macOS arm64**
(`aarch64-apple-darwin`). Linux arm64 and Linux x86-64 ports, movable stacks,
and comparative performance measurements remain open; see
[the implementation plan](book/plan.md) for current milestone status.

### Quickstart (macOS arm64)

```sh
cargo run -p finchc -- build examples/hello_42.finch -o /tmp/hello_42 && /tmp/hello_42
cargo run -p finchc -- run examples/travel_quote.finch
cargo test --workspace
```

## From sequential to concurrent

A travel app needs prices for a flight and a hotel. Both lookups return
`Result<Int, CostError>`. With ordinary `let` bindings, the hotel lookup
waits for the flight price.

```swift
func quote(for trip: Trip) -> Result<Int, CostError> {
    let air = flight(trip)?
    let room = hotel(trip)?
    return .ok(air + room)
}
```

The two lookups are independent. To run them together, add `par` in
two places. The function signature and the call site stay the same.

```swift
func quote(for trip: Trip) -> Result<Int, CostError> {
    par let air = flight(trip)?
    par let room = hotel(trip)?
    return .ok(air + room)
}
```

Each [`par let`](book/parallel.md) starts a child task. The first read of
each price waits for its task. If the flight costs 300 and the room costs
200, `quote(for: trip)` returns `.ok(500)`.

What if the hotel lookup fails while the flight lookup is still waiting?
The [`?` on the hotel call](book/errors.md#propagation-in-parallel-work)
requests cancellation of the flight lookup immediately, even though the
addition reads `air` first. Both children finish cleanup before `quote`
returns the error.

## Values, references, and actors

Both tasks can share a `Trip` because its fields are a string and an
integer. To compare destinations, copy the trip and change just the city.

```swift
struct Trip {
    let city: String
    let nights: Int
}

let rome = Trip(
    city: "Rome",
    nights: 3
)
let paris = rome.copy(
    city: "Paris"
)

let first = quote(for: rome)
let second = quote(for: paris)
```

The compiler supplies [`copy`](book/construction.md#synthesized-copy).
Both trips last three nights. The original still takes you to Rome.
In `quote(for: paris)`, `for` is the [argument label](book/calls.md)
and `trip` is the name the function uses inside its body.

A database connection is a class. Assign `let saved = connection` and
both names refer to the same open connection. You can use either name
on the owning task. The compiler [rejects parallel queries](book/request.md)
through those two names because they would share one connection.

Even [actors](book/state.md#one-owner-several-methods) fit this model.
One task owns a cache and processes one request at a time. Clients copy
a struct holding a `Service<Cache>` handle. Each copy reaches the same
owner, and the cache stays private. There’s no `actor` keyword.

## Read Designing Finch

Start with [one request, two tasks](book/request.md) or browse the
[full table of contents](book/SUMMARY.md).

- **Writing applications** — [Everyday Finch](book/everyday.md),
  [typed errors](book/errors.md), and [design patterns](book/patterns.md)
- **Concurrency** — [Green threads](book/tasks.md),
  [scheduling and I/O](book/scheduler.md), and [isolation](book/isolation.md)
- **Memory** — [ARC](book/memory.md), [resource cleanup](book/resources.md),
  and [experiments with reference cycles](book/cycles.md)
- **Implementation** — [First native executable](book/compiler.md),
  [Rust imports](book/interop.md), and [the implementation plan](book/plan.md)

The [design decisions](book/decisions.md) explain what’s settled and
which questions still need experiments.

To read locally, install [mdBook](https://rust-lang.github.io/mdBook/)
and run this from the repository root.

```sh
mdbook serve --open
```

For an offline copy, run `mdbook build` and open `target/book/index.html`.
