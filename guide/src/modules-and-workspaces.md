# Modules, Packages, and Workspaces

Finch keeps project structure predictable: a directory defines a module, declarations are private by default, and `finch.toml` wires packages and multi-crate workspaces together.

## Directory as module and `pub` visibility

Every directory containing `.finch` files forms a **module**. Files in the same directory share one module namespace and can see each other's module-private declarations without extra imports.

Declarations are **module-private by default**. Mark types, fields, functions, methods, traits, and type aliases with `pub` to export them to other modules or downstream packages:

```finch
// crates/metrics/src/lib.finch

pub struct Sample: Equatable, Debug {
    pub let name: String
    pub let value: Int
}

// Private helper visible only inside this module
func clampNonNegative(_ n: Int) -> Int {
    if n < 0 { return 0 }
    return n
}

pub func makeSample(name: String, value: Int) -> Sample {
    Sample(name: name, value: clampNonNegative(value))
}
```

If another package tries to call `metrics.clampNonNegative(5)`, `finch check` rejects it at compile time with a visibility diagnostic.

### Importing modules

Use `import` at the top of a file to bring a standard library module, sibling submodule, local package dependency, or Rust bridge module into scope:

```finch,ignore
import tasks
import sync
import io
import json
import metrics
```

## Packages: binaries and libraries

A Finch package has a `finch.toml` manifest at its root and source files under `src/`:

| Path | Role |
| --- | --- |
| `src/lib.finch` | Library root (makes the package importable by other packages and by its own binaries) |
| `src/main.finch` | Default executable entry point (`func main()`) |
| `src/bin/<name>.finch` | Additional named executable binaries in the same package |
| `tests/<name>.finch` | Integration test suites compiled against the package's public library API |

Scaffold a new library package with `--lib`:

```sh
finch new --lib core_stats
```

Or initialize a package inside an existing directory:

```sh
finch init --bin
```

A package can contain **both** `src/lib.finch` and `src/main.finch` (plus any number of `src/bin/*.finch` tools). Put reusable logic in `src/lib.finch` and keep `src/main.finch` thin.

## Local dependencies and dev-dependencies

In a package's `finch.toml`, declare local Finch library dependencies under `[dependencies]` and test-only dependencies under `[dev-dependencies]`:

```toml
[package]
name = "order_service"
version = "0.1.0"

[dependencies]
core_stats = { path = "../core_stats" }

[dev-dependencies]
test_fixtures = { path = "../test_fixtures" }
```

Packages listed under `[dev-dependencies]` are linked **only** during `finch test`, keeping production binaries lean.

> **Note:** Local `{ path = "..." }` and `{ workspace = true }` Finch dependencies and `[rust.<pkg>]` crate imports are supported today. Remote third-party registry dependencies are not yet enabled; specifying a bare version string produces a diagnostic directing you to `{ path = "..." }` or `{ workspace = true }`.

## Multi-package workspaces

When an application grows into multiple shared libraries and executables, group them in a **workspace** so they share one `target/` directory, build cache, and consistent dependency versions.

Create a root `finch.toml` with `[workspace]` and `[workspace.dependencies]`:

```toml
[workspace]
members = [
    "crates/finch_metrics",
    "crates/finch_wire",
    "apps/pulse_hub",
]

[workspace.dependencies]
finch_metrics = { path = "crates/finch_metrics" }
finch_wire = { path = "crates/finch_wire" }
```

Member packages opt into shared workspace dependencies with `{ workspace = true }`:

```toml
# apps/pulse_hub/finch.toml
[package]
name = "pulse_hub"
version = "0.1.0"

[dependencies]
finch_metrics = { workspace = true }
finch_wire = { workspace = true }
```

Here `pulse_hub` depends on both `finch_metrics` and `finch_wire`, and `finch_wire` also depends on `finch_metrics`. Finch resolves the diamond dependency graph cleanly, compiles each shared library once into `target/debug/deps/`, and links the final executable.

### Everyday workspace commands

Run commands from the workspace root or any member directory (`finch` walks up parent directories to find the workspace automatically):

```sh
# Inspect the resolved dependency tree (diamond shared packages marked with `(*)`)
finch tree

# Type-check every package in the workspace
finch check --workspace

# Build all binaries in the workspace
finch build --workspace --bins

# Run a specific binary in a specific workspace member
finch run -p pulse_hub --bin pulse_hub

# Run unit and integration tests across the entire workspace
finch test --workspace

# Format all packages in the workspace
finch fmt --workspace
```

Use `-p <package>` to focus `check`, `build`, `run`, `test`, `fmt`, or `tree` on one member, and pass `-v` (`--verbose`) to `finch build` to see which packages are rebuilt versus `Fresh`.

You now have everything needed to structure multi-crate Finch projects. Move on to Part IV to harness Finch's concurrency model in [Green Threads, `par let`, and Scoped Tasks](green-threads.md).
