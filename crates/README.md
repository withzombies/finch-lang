# Finch toolchain

Run Cargo commands from the repository root. To build a working set of
tools and a matching native runtime, use [the installer](../scripts/install-finch.sh).
Each link below opens the crate's README with its entry points and tests.

## Using the tools

| Tool | Start here |
| --- | --- |
| [`finch`](finch-pkg/README.md) | Packages, workspaces, builds, tests and command reference |
| [`finch lint`](finch-lint/README.md) | All lint rules, optional API checks, suppressions and fixes |
| [`finch fmt`](finch-fmt/README.md) | Formatting, file selection and CI checks |
| [`finchc`](finchc/README.md) | Standalone scripts, compiler dumps, doctests and API documentation |
| [`finch-lsp`](finch-lsp/README.md) | Editor diagnostics, quick fixes and navigation |

## Following a program

The [`hello_42` example](../examples/hello_42.finch) is a small input for
`finchc dump-ast`, `dump-hir`, `dump-mir` and `dump-clif`.

1. [`finch-syntax`](finch-syntax/README.md) tokenizes and parses source.
2. [`finch-sema`](finch-sema/README.md) resolves calls, checks types and proves isolation.
3. [`finch-mir`](finch-mir/README.md) builds and verifies explicit control flow.
4. [`finch-interp`](finch-interp/README.md) runs supported MIR for debugging.
   [`finch-codegen`](finch-codegen/README.md) compiles it to native objects.
5. [`finch-rt`](finch-rt/README.md) provides the native scheduler, memory management and I/O.

[`finch-diagnostics`](finch-diagnostics/README.md) tracks locations and
renders errors throughout these stages. [`finch-abi`](finch-abi/README.md)
defines the shared binary contracts. [`finch-text`](finch-text/README.md)
renders f-string fields for both the interpreter and native runtime.
[`finch-stamp`](finch-stamp/README.md) identifies the runtime's sources, so
that the compiler never links a runtime built from others.
[`finch-project`](finch-project/README.md) reads `finch.toml`, `[sources]`
and `finch.lock` for the compiler, the build tool, the editor and the
binding generator.

## Calling Rust

[`finch-bindgen`](finch-bindgen/README.md) generates wrappers for selected
Rust APIs. An adapter can use [`finch-runtime`](finch-runtime/README.md)
to request services from the running Finch program.

The examples and stress fixtures have independent Cargo manifests. For
a small export list, read [`rust_stats`](../examples/rust_interop_demo/rust_stats/README.md).
For a larger adapter built with public crates, read [`agent_terminal`](../examples/finch_agent/terminal/README.md).

| Rust callback fixture | What it checks |
| --- | --- |
| [Tickets](../stress/rust_callbacks/tickets/callbacks/README.md) | Exclusive handoff and early release |
| [Feeds](../stress/rust_callbacks/feeds/callbacks/README.md) | Two readers sharing a synchronized handle |
| [Futures](../stress/rust_callbacks/futures/callbacks/README.md) | Borrowed data, cancellation and late wakes |
| [SDK](../stress/rust_callbacks/sdk/callbacks/README.md) | Local tasks, timers and owned blocking work |
| [Tokio](../stress/rust_callbacks/tokio_driver/callbacks/README.md) | Entering and leaving a foreign runtime |
