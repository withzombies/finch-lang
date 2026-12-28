# Reading the Finch standard library

For a tour by task, see the [standard library guide](../guide/src/stdlib/intro.md).
To see what a call does, open its Finch source. Most directories have an
entry file named after the import. The opening comments point to related
files. Public declarations and their `///` documentation come first.
Private helpers follow the operations they support. Look for `*_tests.finch`
to see edge cases and failure paths.

| I want to understand | Start here | Then follow |
| --- | --- | --- |
| Managing an owned resource | [Lifetime and cleanup audit](../guide/src/stdlib/resource-lifetimes.md) | [Handle blocks](io/io.finch), [staged writes](fs/output.finch), [cancellation cases](io/io_tests.finch) |
| Making an HTTP request | [Convenience calls and clients](http/http.finch) | [Request options](http/request.finch), [test transport](http/mock.finch), [client tests](http/client_tests.finch) |
| Exchanging WebSocket messages | [Client and limits](websocket/websocket.finch) | [Handshake](websocket/handshake.finch), [connection](websocket/connection.finch), [wire format](websocket/frames.finch) |
| Accepting WebSocket connections | [Opening checks and policy](websocket/accept.finch) | [Sending from other tasks](websocket/sender.finch), [protocol switches](http/upgrade.finch), [tests](websocket/accept_tests.finch) |
| Serving a route | [Routing](http/routing.finch) | [Middleware](http/middleware.finch), [server](http/server.finch) |
| Keeping operations under a directory | [Filesystem calls](fs/fs.finch) | [Root](fs/root.finch), [tests](fs/root_tests.finch) |
| Starting a child process | [Commands](process/command.finch) | [Pipelines](process/pipeline_tests.finch), [explicit shell use](process/shell.finch) |
| Iterating a second time | [Sources and iterators](iter/iter.finch) | [Pull adapters](iter/pull.finch), [tests](iter/pull_tests.finch) |
| Handling text and bytes | [Strings](core/strings.finch) | [Encoding](core/text_encoding.finch), [integer parsing](core/integers.finch) |
| Writing a client for a server | [Guide](../guide/src/stdlib/writing-a-driver.md), [connections](connections/connections.finch) | [Turns and blocks](connections/link.finch), [pool](connections/pool.finch), [driver checks](connections/kit.finch), [example](connections/example_tests.finch) |
| Listening to PostgreSQL and Redis | [Guide](../guide/src/stdlib/listening.md), [events](pubsub/pubsub.finch) | [One connection for many loops](pubsub/channels.finch), [the reader](pubsub/reading.finch), [what a driver adds](pubsub/server.finch), [tests](pubsub/churn_tests.finch) |
| Reading database rows | [SQL](sql/sql.finch) | [Rows](sql/rows.finch), [decoding](sql/decoding.finch), [queries](sql/query_tests.finch), [many rows](sql/insert_rows.finch) |
| Styling output | [Terminal](term/term.finch) | [Styles](term/style.finch), [layout](term/layout.finch) |

A few imports share a directory. `math`, `strings` and `collections` each
own a different group of files under `core/`. For `time`, start in
[duration.finch](time/duration.finch). The compiler supplies `json.encode`
and `json.decode`, and [json.finch](json/json.finch) describes their errors.
[Codec helpers](codec/codecs.finch) and
[round-trip tests](codec/codecs_tests.finch) show how Finch code uses them.
[cbor_tests.finch](codec/cbor_tests.finch) is a whole format of its own, with
lists, limits and [paths in its errors](codec/error_paths.finch).

## Designing an API

Finch should make full use of the machine by default. Follow
[Design for the whole machine](../AGENTS.md#design-for-the-whole-machine).
Before publishing, answer these questions in the documentation or the tests:

- Can several tasks use the value at once? If not, what is the reason?
- What happens when they do: overlap, wait for a turn, or an error?
- Can the caller process results on every core while they arrive?
- What bounds the memory if one side is slower?
- What stops, and what is cleaned up, when the caller leaves early?

## Publishing an API

`mdbook build` checks the examples and generates the [API reference](../guide/src/api/index.md)
from the same production imports the compiler uses. Open
`target/book/api/index.html` to search it. The language server and the
book share signature formatting and the list of built-in properties. That
list is `BuiltinProperty` in the checker, which later stages also match.

- Start each implementation file with a `//` introduction and a fenced
  `finch` example. [The numeric conversions](core/integers.finch) show
  the format. Use a small, self-contained program with an observable result.
- Put a `///` explanation above each public declaration, field, trait
  requirement and enum case. The book links each entry to its source.
- Compiler-provided declarations get their signatures from semantic
  analysis. Add their explanations to [native-docs.tsv](native-docs.tsv).
  Keys are qualified by type or module. Use `Type.case.name` for a variant
  so a method with the same name can have its own explanation, `Type.init`
  for a constructor the checker handles itself and the name of the page for
  a type without a declaration, such as `Array`. A test rejects a row that
  names nothing.
- [mutations.tsv](mutations.tsv) lists functions that are easy to confuse or to
  forget, for [`finch mutate`](../guide/src/mutation-tests.md). Add a row if a test
  can see the difference every time.
- When adding an import, create a short chapter like
  [strings.md](../guide/src/api/strings.md) with the module marker, then
  link it from [the index](../guide/src/api/index.md) and
  [the book contents](../guide/src/SUMMARY.md).

Run `cargo test -p finchc --lib stdlib_docs` to check coverage. To execute
the examples with the current workspace toolchain, run
`cargo run --release -p finchc -- doctest guide/src/api --run`.

## Working on a module

Build the compiler in the checkout you are testing. The compiler embeds
the library and recognizes its private `rt_*` calls only in registered
sources from that checkout. A downloaded compiler can run programs that
import `bignum`, for example. A downloaded compiler cannot supply private
declarations to a second copy of the implementation. If an unchanged
copy fails to resolve those calls or its own native import, `E0206` points
to the first failed lookup. An edited copy gets ordinary diagnostics.

After editing a module, rebuild the tools and pass any of the module's
registered files to `finchc test`. Run these commands at the repository root.

```sh
cargo build -p finchc -p finch-rt
target/debug/finchc test stdlib/http/routing.finch --runtime-lib target/debug/libfinch_rt.a
```

The [toolchain workflow](../.github/workflows/toolchains.yml) also tests
each directory with optimizations on all three platforms before publishing
the packages. To reproduce one of those runs locally, build the compiler
and runtime together.

```sh
cargo build --release --locked -p finchc -p finch-rt
target/release/finchc test stdlib/regex/ --release --runtime-lib target/release/libfinch_rt.a
```

When adding a file, register its path once under the correct import in
[standard_sources.rs](../crates/finch-sema/src/module_loader/standard_sources.rs).
A new module takes a new row there, with an unused number below
`ModuleId::FIRST_USER`. Never change or reuse a number.
Rebuild the compiler and runtime together after changing this list. If a
directory contains an unlisted file, Finch withholds private runtime
declarations from the entire directory. An E0205 diagnostic points to
the extra file. Check its registration and run the freshly built compiler
from `target/release` as shown above.
Keep helpers private and put test-only imports behind `@Test import`.
The source registry test checks that every file belongs to one module. The
native suite checks that every declared test runs.

Each import and the prelude also have
[tests drawn from three maintained projects](../stress/stdlib/reference/README.md).
Put public client tests there. Keep tests that use private
protocol peers in the module itself. Include a permalink to the upstream
case and make the expected Finch behavior explicit.

```sh
cargo test -p finch-sema --test stdlib_typecheck
cargo test -p finchc --test stdlib_native_exec
```
