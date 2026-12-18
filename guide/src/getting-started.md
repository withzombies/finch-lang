# Installing & Your First Finch Project

Finch ships with two command-line tools:

- **`finch`** — the project manager and everyday developer CLI for creating packages, building workspaces, running programs, executing tests, formatting code, and launching the language server.
- **`finchc`** — the underlying single-file and package compiler driver, handy for quick standalone `.finch` scripts and compiler inspection.

## Building and installing the toolchain

Finch's toolchain is written in Rust. On macOS arm64, ensure you have a recent Rust toolchain (`rustup` / `cargo`) and Xcode Command Line Tools (`cc`) installed, then install `finch`, `finchc`, and `finch-lsp` from the repository root:

```sh
cargo install --path crates/finch-pkg
cargo install --path crates/finchc
cargo install --path crates/finch-lsp
```

Verify that `finch` is on your `PATH`:

```sh
finch --version
finch help
```

> **Tip:** If you prefer not to install binaries globally while working inside the repository, you can replace `finch` with `cargo run -p finch-pkg --` and `finchc` with `cargo run -p finchc --`.

## Creating your first project

Use `finch new` to scaffold a new executable package:

```sh
finch new hello_finch
cd hello_finch
```

This creates a standard Finch package layout:

```text
hello_finch/
├── finch.toml
└── src/
    └── main.finch
```

Open `finch.toml`:

```toml
[package]
name = "hello_finch"
version = "0.1.0"
```

And open `src/main.finch`:

```finch
func main() {
    print("Hello, Finch!")
}
```

Every executable Finch package defines a `func main()` entry point inside `src/main.finch`. `print` is one of the five functions in the Finch prelude (`print`, `assert`, `precondition`, `scoped`, and `withScope`), so no `import` is required.

## Running, checking, and building

From inside `hello_finch/`, build and run your program:

```sh
finch run
```

```text
Hello, Finch!
```

`finch run` compiles your package into `target/debug/hello_finch` and executes the resulting native binary. To forward command-line arguments to your program, place them after `--`:

```sh
finch run -- --verbose
```

### Everyday commands at a glance

| Command | What it does |
| --- | --- |
| `finch check` | Type-checks and validates isolation without linking an executable — fastest feedback loop |
| `finch build` | Compiles a debug native binary into `target/debug/<name>` |
| `finch build --release` | Compiles an optimized release binary into `target/release/<name>` |
| `finch run` | Builds (if needed) and runs the package binary |
| `finch test` | Runs all `@Test` unit tests in `src/` and integration tests in `tests/` |
| `finch fmt` | Formats all `.finch` files in the package in place (`--check` verifies formatting for CI) |
| `finch lint` | Runs 12 Clippy-style static lint rules (`--deny-warnings` / `-D warnings` fails on warnings) |
| `finch tree` | Displays the package's Finch and Rust dependency graph |
| `finch clean` | Removes `target/` and cached build artifacts |

Try building a standalone release executable and running it directly:

```sh
finch build --release
./target/release/hello_finch
```

The produced binary links the Finch runtime statically and has no dependency on `finch`, `finchc`, or `cargo` at runtime.

## Adding a quick test and formatting

Edit `src/main.finch` to add a helper function and a unit test marked with `@Test`:

```finch
func greeting(for name: String) -> String {
    "Hello, \(name)!"
}

func main() {
    print(greeting(for: "Finch"))
}

@Test
func greetsByName() {
    #expect(greeting(for: "Finch") == "Hello, Finch!")
}
```

Format the file, verify types, and run the test suite:

```sh
finch fmt
finch lint
finch check
finch test
```

You will learn much more about `@Test`, `#expect`, integration test suites, and `finch fmt` in [Testing, Formatting, and Editor Setup](testing-formatting-and-editors.md).

## Running single-file scripts with `finchc`

When you want to experiment with a single `.finch` file without creating a `finch.toml` package, use `finchc` directly:

```sh
# Compile and run a single file immediately
finchc run examples/hello_42.finch

# Compile a single file to a specific standalone executable
finchc build examples/travel_quote.finch -o /tmp/travel_quote
/tmp/travel_quote

# Type-check a single file without linking
finchc check examples/travel_quote.finch

# Run @Test functions in a single file
finchc test my_test.finch
```

With the toolchain running, compare Finch with your current language in [Coming from Swift, Go, Ruby, or Python](coming-from.md), dive into the language fundamentals in [Variables, Types, and Control Flow](basics.md), or jump straight into a real multi-module CLI in [Project: Building a Concurrent Website Archiver](projects/website-archiver.md).
