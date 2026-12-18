[![Finch](assets/finch/marketing/finch-banner.svg)](guide/src/intro.md)

<p align="center">
  <strong>Concurrent native programs that are easy to write and fast to run.</strong>
</p>

<p align="center">
  <a href="guide/src/intro.md"><strong>The Finch Programming Language</strong></a> ·
  <a href="guide/src/stdlib/intro.md"><strong>Standard Library Reference</strong></a> ·
  <a href="guide/src/SUMMARY.md">Contents</a> ·
  <a href="book/intro.md">Design Archive (Deprecated)</a>
</p>

## What is Finch?

Finch is a compiled native application language with Go-style lightweight green threads and Swift-style value types. Its design puts developer ergonomics, memory safety, and runtime performance first:

- **Make concurrency easy.** Change `let` to `par let` to overlap independent calls, or spawn dynamic children in `withScope`. The enclosing scope handles cancellation and cleanup.
- **TBB-inspired streaming pipelines.** Compose `tasks.withPool(limit:)`, `streams.worklist(seeds:, dedupBy:)`, `.tryParMap`, and `.batched` over a single shared worker quota with downstream-first priority and deadlock-free inline fallback.
- **Green threads without function coloring.** Run thousands of lightweight tasks on a pool of OS threads (M:N). Any ordinary function can wait on I/O — there is no `async` or `await`.
- **Simple value ownership.** Structs and collections are copy-on-write value types with compiler-synthesized `.copy(...)`. Classes are task-local reference types with identity and no inheritance.
- **Deterministic ARC without tracing GC pauses.** Automatic reference counting reclaims objects when their last strong reference disappears, with no lifetime annotations or move-only types.
- **Compile-time data-race freedom.** The compiler derives `Send` for safe sharing, keeps classes task-local, and checks exclusive `sending` transfers before code ever runs.
- **Synthesized JSON & SQL codecs.** Add `: Encode, Decode` to structs and enums (including `[T]`, `[String: V]`, and `Float64`) for strict JSON round-trips and automatic `snake_case` SQL row decoding — zero macros or runtime reflection.
- **Explicit typed errors.** Fallible operations return `Result<T, E>` with postfix `?` — no exceptions, `try`, `catch`, or `throws`.
- **39-module batteries-included stdlib & unified CLI.** Ships `http`, `tls`, `sql`, `sqlite`, `postgres`, `mysql`, `redis`, `uri`, `cli`, `fmt`, `term`, `json`, `regex`, `crypto`, `compress`, `log`, `trace`, and more — paired with `finch fmt`, 12-rule `finch lint`, `@Test`, and `finch-lsp`.
- **Formally verified runtime & single native executable.** Compiles ahead of time to native machine code linked with `finch-rt` (verified with Kani bounded model checking, Miri Stacked/Tree Borrows, and ARMv8-A assembly proofs), with seamless `[rust.<pkg>]` crate imports when needed.

**Platform status:** The `finch` project CLI, `finchc` compiler, `finch-lsp` language server, M:N runtime (`finch-rt`), standard library (39 modules), Rust import bridge (`finch-bindgen`), editor integrations (`editors/`), and native examples (`examples/`) are implemented and tested on **macOS arm64** (`aarch64-apple-darwin`) and **Linux arm64** (`aarch64-unknown-linux-gnu` with native `io_uring`). Linux x86-64 remains planned.

## Quickstart (macOS arm64)

Build and run a project with `finch`, or run a standalone `.finch` file directly with `finchc`:

```sh
# Install the toolchain locally
cargo install --path crates/finch-pkg
cargo install --path crates/finchc
cargo install --path crates/finch-lsp

# Create, check, test, format, and run a Finch project
finch new hello_finch && cd hello_finch
finch run
finch test
finch fmt --check
finch lint

# Or run standalone examples directly from the repository root
cargo run -p finchc -- run examples/travel_quote.finch
cargo run -p finchc -- build examples/hello_42.finch -o /tmp/hello_42 && /tmp/hello_42
cargo test --workspace
```

## From sequential to concurrent

With ordinary `let` bindings, two independent lookups wait in sequence:

```swift
func quote(for trip: Trip) -> Result<Int, CostError> {
    let air = flight(trip)?
    let room = hotel(trip)?
    return .ok(air + room)
}
```

Add `par` in two places to overlap them on green threads — the function signature and every call site stay unchanged:

```swift
func quote(for trip: Trip) -> Result<Int, CostError> {
    par let air = flight(trip)?
    par let room = hotel(trip)?
    return .ok(air + room)
}
```

If `hotel(trip)` fails while `flight(trip)` is still waiting, `?` immediately requests cancellation of the sibling task and drains both children before `quote(for:)` returns the error.

For multi-stage workloads, compose a self-feeding `streams.worklist` and fallible `.tryParMap` stages inside one shared `tasks.withPool`:

```swift
tasks.withPool(limit: config.concurrency) {
    streams.worklist(seeds: [seed], dedupBy: { u in u }) { url, feeder in
        fetchPage(url, feeder: feeder)
    }
        .tryParMap { page in preparePage(page) }
        .tryParMap { page in writePage(page) }
        .batched(size: 50, flushAfterMs: 100)
}
```

See the full walkthrough in [Project: Building a Concurrent Website Archiver](guide/src/projects/website-archiver.md).

## Read the book

Finch ships one unified developer book plus the archived historical design record:

- **[The Finch Programming Language](guide/src/intro.md)** (`guide/`) — Complete user guide, end-to-end [Concurrent Website Archiver walkthrough](guide/src/projects/website-archiver.md), and [Standard Library Reference](guide/src/stdlib/intro.md) covering installation, language fundamentals, value types, traits, workspaces, green threads, isolation, actors (`Service`), mutexes, streaming pipelines, TCP/HTTP/TLS networking, SQL, JSON codecs, Rust interop, testing, formatting, linting, editor setup, and all 39 standard library modules.
- **[Verification Report: Kani, Miri & AArch64 Assembly Proofs](docs/verification-report.md)** — Engineering write-up of Finch's 497 Kani harnesses (93 direct CBMC proofs), 100% `finch-rt` `unsafe` coverage gate (1,316 tagged sites), Miri Stacked/Tree Borrows suite, 4-layer ARMv8-A assembly decoder (macOS Mach-O & Linux ELF), `io_uring` buffer-ownership proofs, and every real bug caught and fixed.
- **[Designing Finch](book/intro.md)** (`book/`, **deprecated**) — Preserved historical language-design and compiler-planning archive (including `book/gemini.md` and `archive/gemini.txt`).

To read locally, install [mdBook](https://rust-lang.github.io/mdBook/) and run from the repository root:

```sh
# Read The Finch Programming Language (User Guide + Standard Library Reference)
mdbook serve --open

# Build offline HTML copies
mdbook build                 # -> target/book/index.html (Unified Book)
mdbook build book            # -> target/design-book/index.html (Deprecated Design Archive)
```
