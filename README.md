[![Finch](assets/finch/marketing/finch-banner.svg)](guide/src/intro.md)

<p align="center">
  <strong>Concurrent native programs that are easy to write and fast to run.</strong>
</p>

<p align="center">
  <a href="guide/src/intro.md"><strong>The Finch Programming Language</strong></a> ·
  <a href="stdlib-book/src/intro.md"><strong>The Finch Standard Library</strong></a> ·
  <a href="guide/src/SUMMARY.md">Contents</a> ·
  <a href="book/intro.md">Design Archive (Deprecated)</a>
</p>

## What is Finch?

Finch is a compiled native application language with Go-style lightweight green threads and Swift-style value types. Its design puts developer ergonomics, memory safety, and runtime performance first:

- **Make concurrency easy.** Change `let` to `par let` to overlap independent calls, or spawn dynamic children in `withScope`. The enclosing scope handles cancellation and cleanup.
- **Green threads without function coloring.** Run thousands of lightweight tasks on a pool of OS threads (M:N). Any ordinary function can wait on I/O — there is no `async` or `await`.
- **Simple value ownership.** Structs and collections are copy-on-write value types with compiler-synthesized `.copy(...)`. Classes are task-local reference types with identity and no inheritance.
- **Deterministic ARC without tracing GC pauses.** Automatic reference counting reclaims objects when their last strong reference disappears, with no lifetime annotations or move-only types.
- **Compile-time data-race freedom.** The compiler derives `Send` for safe sharing, keeps classes task-local, and checks exclusive `sending` transfers before code ever runs.
- **Explicit typed errors.** Fallible operations return `Result<T, E>` with postfix `?` — no exceptions, `try`, `catch`, or `throws`.
- **Single native executable.** Compiles ahead of time to native machine code linked with the runtime, with seamless `[rust.<pkg>]` crate imports when needed.

**Platform status:** The `finch` project CLI, `finchc` compiler, `finch-lsp` language server, M:N runtime (`finch-rt`), standard library (`stdlib/`), Rust import bridge (`finch-bindgen`), editor integrations (`editors/`), and native examples (`examples/`) are implemented and tested on **macOS arm64** (`aarch64-apple-darwin`). Linux arm64 and Linux x86-64 ports remain planned.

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

# Or run standalone examples directly from the repository root
cargo run -p finchc -- run examples/travel_quote.finch
cargo run -p finchc -- build examples/hello_42.finch -o /tmp/hello_42 && /tmp/hello_42
cargo test --workspace
```

## From sequential to concurrent

With ordinary `let` bindings, two independent lookups wait in sequence:

```finch
func quote(for trip: Trip) -> Result<Int, CostError> {
    let air = flight(trip)?
    let room = hotel(trip)?
    return .ok(air + room)
}
```

Add `par` in two places to overlap them on green threads — the function signature and every call site stay unchanged:

```finch
func quote(for trip: Trip) -> Result<Int, CostError> {
    par let air = flight(trip)?
    par let room = hotel(trip)?
    return .ok(air + room)
}
```

If `hotel(trip)` fails while `flight(trip)` is still waiting, `?` immediately requests cancellation of the sibling task and drains both children before `quote(for:)` returns the error.

## Read the books

Finch ships two primary developer books plus the archived historical design record:

- **[The Finch Programming Language](guide/src/intro.md)** (`guide/`) — Primary user guide covering installation, language fundamentals, value types, traits, workspaces, green threads, isolation, actors (`Service`), mutexes, streams, TCP networking, JSON codecs, Rust interop, testing, formatting, and editor setup.
- **[The Finch Standard Library](stdlib-book/src/intro.md)** (`stdlib-book/`) — API reference for the prelude, core types, UTF-8 strings, copy-on-write collections, `Duration`, `tasks`, `sync`, `streams`, `io`, `Json`, and `Tiny`.
- **[Designing Finch](book/intro.md)** (`book/`, **deprecated**) — Preserved historical language-design and compiler-planning archive (including `book/gemini.md` and `archive/gemini.txt`).

To read locally, install [mdBook](https://rust-lang.github.io/mdBook/) and run from the repository root:

```sh
# Read The Finch Programming Language (User Guide)
mdbook serve --open

# Read The Finch Standard Library (API Reference)
mdbook serve stdlib-book --open

# Build offline HTML copies
mdbook build                 # -> target/book/index.html (User Guide)
mdbook build stdlib-book     # -> target/stdlib-book/index.html (Stdlib Reference)
mdbook build book            # -> target/design-book/index.html (Deprecated Design Archive)
```
