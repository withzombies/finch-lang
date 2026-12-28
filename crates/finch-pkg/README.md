# `finch`

Use `finch` to create, build, run and check a Finch project. The Cargo
package in this directory is `finch-pkg`. It installs the executable
`finch`. For a single source file or an IR dump, see [`finchc`](../finchc/README.md).

## Start a project

From the repository root, run [the installer](../../scripts/install-finch.sh).
It installs the package tool, compiler, language server and matching native
runtime. Put the installation's `bin` directory on your `PATH`.

```sh
./scripts/install-finch.sh
finch new birdhouse
cd birdhouse
finch check
finch test
finch run
```

The generated program prints `Hello from birdhouse! answer=42`. Change
`answer()` in `src/main.finch` and run `finch test` again. The `@Test`
next to it checks for `42`. For an existing directory, use `finch init`.
Use `--lib` with either command to start a library.

| Path | Purpose |
| --- | --- |
| `finch.toml` | Package name, version, dependencies and optional Rust bindings |
| `src/main.finch` | Default binary entry point |
| `src/lib.finch` | Library entry point |
| `src/bin/` | Additional binary targets |
| `tests/` | Integration tests that use the package's public API |
| `target/debug/`, `target/release/` | Native build output for each profile |

## Work on an existing project

Run a command inside a package, or supply `--manifest-path` from another
directory. The [workspace demo](../../examples/workspace_demo/finch.toml)
builds two libraries and an application. Try these from the repository root.

```sh
manifest=examples/workspace_demo/finch.toml
finch check --manifest-path "$manifest" --workspace
finch tree --manifest-path "$manifest" -p pulse_hub
finch run --manifest-path "$manifest" -p pulse_hub
finch test --manifest-path "$manifest" --workspace
finch build --manifest-path "$manifest" -p pulse_hub --release
```

`-p` selects a package. `--bin` selects a binary inside that package.
Pass arguments after `--` so they reach the program. For example,
`finch run --manifest-path examples/finch_agent/finch.toml -- --help`
builds the Rust terminal adapter and prints the agent's own help.

## Command guide

| Command | What it does |
| --- | --- |
| `new`, `init` | Create or initialize an application or library. Set a different package name with `--name`. |
| `check` | Check types, imports and isolation without linking an executable. |
| `build` | Build the selected targets. Use `--lib`, `--bins` or `--bin NAME` to choose what to build. Add `-v` for build details. |
| `run` | Build and run a binary. `--release` selects optimized code. |
| [`interpret`](../finch-interp/README.md) | Execute the supported single-task subset of verified MIR. Use `--compare` to check optimized behavior. |
| `test` | Run `@Test` functions. Use a name substring to filter, `--lib` for library tests or `--test NAME` for one integration suite. Each case runs in a process of its own, `--jobs N` at a time. `--repeat N` runs each one that often. |
| `doctest` | Check Finch blocks in Markdown. `--run` executes runnable blocks, `--extended` includes design lints and `--deny-warnings` enforces clean examples. |
| [`fmt`](../finch-fmt/README.md) | Format source in place. `--check` prints the proposed diff and leaves files alone. |
| [`lint`](../finch-lint/README.md) | Review the checked program. `--list` shows every rule. `--extended` adds design advice and `--dry-run` previews fixes. |
| `metadata`, `tree` | Inspect the workspace as JSON or read a dependency tree in the terminal. |
| `clean` | Remove generated `target/` and `.finch-cache/` artifacts for the selected workspace. |
| [`lsp`](../finch-lsp/README.md) | Start the language server on standard input and output. |
| `help` | See options for a command, e.g. `finch help test`. |

For a CI check from the package directory, run `finch fmt --check`,
`finch lint --deny-warnings` and `finch test`. Use `--workspace` on
each for all members. See the [package guide](../../guide/src/modules-and-workspaces.md)
and the [testing chapter](../../guide/src/testing-formatting-and-editors.md)
for target selection and test-only imports.

## Code that no test runs

`finch test --coverage` goes through every stage. The
[guide](../../guide/src/coverage.md) shows what it prints.

1. [`finch-syntax`](../finch-syntax/src/places.rs) finds the places of a file from its
   syntax. The matches there name every form, so a new one needs an answer before
   it compiles. Each place has an `Anchor`: a point of the typed program.
2. [`finch-mir`](../finch-mir/src/lower_hir/fn_lower.rs) puts a `Mark` at each anchor.
   The checks before it never see the marks.
3. [`finch-codegen`](../finch-codegen/src/lower/stmt.rs) reads one byte for each mark.
   While it is zero, the code calls the runtime, which
   [adds a record](../finch-rt/src/test_log.rs) to the log of the test, and then sets it.
4. [`finchc`](../finchc/src/testing/outcome.rs) reads the log after each process, and
   [`coverage`](src/test_runner/coverage.rs) counts the tests of each place.

```sh
# Each form, reached and not reached
cargo test --locked -p finch-pkg --test coverage
# Random programs against a second evaluator
cargo test --locked -p finchc --test coverage_places
# Any module of the library, with its list
FINCH_COVERAGE_MODULES="uri toml" cargo test --locked -p finch-pkg --test coverage_library -- --nocapture
```

## Builds and troubleshooting

`--target` accepts `macos-arm64`, `linux-arm64` and `linux-x64`. Checking
another target evaluates its conditional source. Linking also requires a
matching toolchain and runtime archive. Run the result on that platform.
See [getting started](../../guide/src/getting-started.md) for the setup.

If linking reports missing `rt_` symbols after an update, check which
`finch` and `finchc` are on `PATH` and whether `FINCH_RT_LIB` overrides the
installed archive. Run the installer again from the same checkout. The
installer builds both a project and a standalone program outside the source
tree to catch mismatched installations.

## Working on the driver

Start at [command dispatch](src/lib.rs) and [argument parsing](src/cli.rs).
[Workspace discovery](src/workspace.rs) decides which packages and targets
participate. The [linker](src/linker.rs) builds dependencies and Rust
adapters. The [test runner](src/test_runner.rs) keeps source locations
intact when selecting tests. Run the Rust tests from the repository root.

```sh
cargo build --locked -p finch-rt
cargo test --locked -p finch-pkg
```
