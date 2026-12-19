# Reading the Finch standard library

For a tour by task, see the [standard library guide](../guide/src/stdlib/intro.md).
To see what a call does, open its Finch source. Most directories have an
entry file named after the import. The opening comments point to related
files. Public declarations and their `///` documentation come first.
Private helpers follow the operations they support. Look for `*_tests.finch`
to see edge cases and failure paths.

| I want to understand | Start here | Then follow |
| --- | --- | --- |
| Making an HTTP request | [Convenience calls and clients](http/http.finch) | [Request options](http/request.finch), [test transport](http/mock.finch), [client tests](http/client_tests.finch) |
| Serving a route | [Routing](http/routing.finch) | [Middleware](http/middleware.finch), [server](http/server.finch) |
| Keeping operations under a directory | [Filesystem calls](fs/fs.finch) | [Root](fs/root.finch), [tests](fs/root_tests.finch) |
| Starting a child process | [Commands](process/command.finch) | [Pipelines](process/pipeline_tests.finch), [explicit shell use](process/shell.finch) |
| Iterating a second time | [Sources and iterators](iter/iter.finch) | [Pull adapters](iter/pull.finch), [tests](iter/pull_tests.finch) |
| Handling text and bytes | [Strings](core/strings.finch) | [Encoding](core/text_encoding.finch), [integer parsing](core/integers.finch) |
| Reading database rows | [SQL](sql/sql.finch) | [Rows](sql/rows.finch), [decoding](sql/decoding.finch), [queries](sql/query_tests.finch) |
| Styling output | [Terminal](term/term.finch) | [Styles](term/style.finch), [layout](term/layout.finch) |

A few imports share a directory. `math`, `strings` and `collections` each
own a different group of files under `core/`. For `time`, start in
[duration.finch](time/duration.finch). The compiler supplies `json.encode`
and `json.decode`. [Codec helpers](codec/codecs.finch) and
[round-trip tests](codec/codecs_tests.finch) show how Finch code uses them.

## Working on a module

A change to a standard library file requires rebuilding the tools that
embed it. From the repository root, test one module by passing any of its
registered source files to the rebuilt compiler.

```sh
cargo build -p finchc -p finch-rt
target/debug/finchc test stdlib/http/routing.finch --runtime-lib target/debug/libfinch_rt.a
```

When adding a file, register its path once under the correct import in
[standard_sources.rs](../crates/finch-sema/src/module_loader/standard_sources.rs).
Keep helpers private and put test-only imports behind `@Test import`.
The source registry test checks that every file belongs to one module. The
native suite checks that every declared test runs.

```sh
cargo test -p finch-sema --test stdlib_typecheck
cargo test -p finchc --test stdlib_native_exec
```
