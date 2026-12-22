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

Finch is a compiled native application language with Go-style lightweight threads and Swift-style value types.

- **Make concurrency easy.** Change `let` to `par let` to overlap independent calls, or spawn dynamic children in `withScope`. The enclosing scope handles cancellation and cleanup.
- **TBB-inspired streaming pipelines.** Compose `tasks.withPool(limit:)`, `streams.worklist(seeds:, dedupBy:)`, `.tryParMap`, and `.batched` over a single shared worker quota with downstream-first priority and deadlock-free inline fallback.
- **Green threads without function coloring.** Run thousands of lightweight tasks on a pool of OS threads (M:N). Any ordinary function can wait on I/O — there is no `async` or `await`.
- **Use the whole machine.** Library calls are designed to run in parallel by default, with bounded memory and the same results on one core or many.
- **Choose how data behaves.** A `struct` holds a value, a `class` has identity, and an `actor` serializes access to its state. All three use ordinary method calls.
- **Automatic memory management.** Reference counting manages lifetime. The runtime can reclaim unreachable actor groups, and scoped cleanup gives resources an explicit end.
- **Checked sharing.** Finch derives `Send` for safe sharing. Use `move` at the call site to transfer exclusive ownership to a child. The compiler checks aliases, including through helpers.
- **Synthesized JSON & SQL codecs.** Add `: Encode, Decode` to structs and enums (including `[T]`, `[String: V]`, and `Float64`) for strict JSON round-trips and automatic `snake_case` SQL row decoding — zero macros or runtime reflection.
- **Explicit typed errors.** Fallible operations return `Result<T, E>` with postfix `?` — no exceptions, `try`, `catch`, or `throws`.
- **Batteries included.** The [standard library](guide/src/stdlib/intro.md) covers HTTP, DNS, databases, files, archives, processes, random sources and more. Build, format, lint and test a project with `finch`.
- **Native output.** Compile ahead of time and import selected Rust APIs when needed. Runtime checks include bounded Kani proofs, Miri under both borrow models and register-preservation tests.

Finch targets **macOS arm64**, **Linux arm64** and **Linux x64**. Linux uses `io_uring` when available. On restricted systems, sockets use `epoll` and file operations use a blocking pool. The [installation guide](guide/src/getting-started.md) explains native and cross-target builds.

## Quickstart

[Install a tested package](guide/src/getting-started.md#installing-a-tested-toolchain)
from GitHub Actions or build the toolchain locally.

Build and run a project with `finch`, or run a standalone `.finch` file directly with `finchc`:

```sh
# Install the toolchain locally
./scripts/install-finch.sh

# Create, check, test, format, and run a Finch project
finch new hello_finch
(
    cd hello_finch || exit 1
    finch run
    finch test
    finch fmt --check
    finch lint
)

# Or run standalone examples directly from the repository root
cargo run -p finchc -- run examples/travel_quote.finch
cargo run -p finchc -- build examples/hello_42.finch -o /tmp/hello_42 && /tmp/hello_42
cargo test --workspace
```

Browse the [runnable examples](examples/README.md) or the [toolchain guide](crates/README.md).
The [`finch` command guide](crates/finch-pkg/README.md) covers packages and builds.
See [`finch fmt`](crates/finch-fmt/README.md) for formatting and
[`finch lint`](crates/finch-lint/README.md#all-rules) for every rule and available fix.
If a coding agent writes your Finch project, give it the [Finch skill](skills/finch/SKILL.md).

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

The [website archiver](examples/web_archiver/README.md) puts this to work.
Workers share a `CrawlContext` class so their downloads can overlap.
When two workers discover the same link, the `Frontier` actor gives both
the same local path. Only one worker queues the download. Follow a link
from the first request to the [saved offline page](guide/src/projects/website-archiver.md).

In [Finch Agent](guide/src/projects/finch-agent.md), background workers
report to an actor while a Rust terminal handles keystrokes. The walkthrough
starts with a local test you can run without an API key.

## Read the book

Finch ships one unified developer book plus the archived historical design record:

- **[The Finch Programming Language](guide/src/intro.md)** includes [library guides](guide/src/stdlib/intro.md) and a [searchable API reference](guide/src/api/index.md) generated when you build the book. Learn [when to choose a struct, class or actor](guide/src/choosing-a-type.md).
- **[Runtime verification](docs/verification-report.md)** describes the original checks and bugs they exposed. [RFC regression tests](docs/kani-regressions.md) explain what the newer proofs and native tests cover.
- **[Stress testing Finch](stress/README.md)** shows how to replay a native workload. The [compiler review](docs/compiler-review.md) connects each fix to a test and explains the performance measurements.
- **[Designing Finch](book/intro.md)** (`book/`, **deprecated**) — Preserved historical language-design and compiler-planning archive (including `book/gemini.md` and `archive/gemini.txt`).

To read locally, install [mdBook](https://rust-lang.github.io/mdBook/) and run from the repository root:

```sh
# Read The Finch Programming Language (User Guide + Standard Library Reference)
mdbook serve --open

# Build offline HTML copies
mdbook build                 # -> target/book/index.html (Unified Book)
mdbook build book            # -> target/design-book/index.html (Deprecated Design Archive)
```
