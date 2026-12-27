# Installing & Your First Finch Project

Use `finch` to work with a project and `finchc` to run a single file
or inspect the compiler's output. The same toolchain includes the
`finch-lsp` language server and the native runtime.

## Installing a tested toolchain

For a tagged build, open [Finch releases](https://github.com/withzombies/finch-lang/releases).
Under **Assets**, download your platform's `.tar.gz` and its matching
`.tar.gz.sha256`. The source archives do not include compiled tools.

For a development build or before the first release, open a successful
[Finch toolchains run](https://github.com/withzombies/finch-lang/actions/workflows/toolchains.yml).
Under **Artifacts**, download the package for your host. Unzip the
artifact to get the same two files.

| Host | Package name |
| --- | --- |
| macOS arm64 | `finch-macos-arm64` |
| Linux arm64 | `finch-linux-arm64` |
| Linux x64 | `finch-linux-x64` |

For example, from the directory with the two Linux x64 files, check the
download and add the unpacked tools to the current shell.

```sh
name=finch-linux-x64
sha256sum -c "$name.tar.gz.sha256"
tar -xzf "$name.tar.gz"
export PATH="$PWD/$name/bin:$PATH"
unset FINCH_RT_LIB
finchc --version
```

On macOS use `name=finch-macos-arm64` and
`shasum -a 256 -c "$name.tar.gz.sha256"`. Keep `bin/` and `lib/`
together when you move the installation. The compiler looks for
`libfinch_rt.a` next to the tools.

Both Linux packages from GitHub Actions are built on Ubuntu 24.04.
Their executables reference glibc 2.39. Check your host with
`getconf GNU_LIBC_VERSION`. If it has an older glibc, follow the
[source build instructions](#building-and-installing-the-toolchain)
on that host.

Native builds need a C compiler and linker. On macOS, install Xcode
Command Line Tools. On Linux install development libraries for SQLite,
libcurl and zlib. Projects that import Rust crates also need Rust and
Cargo.

## Building and installing the toolchain

To build from a checkout, install Rust and Cargo alongside the native
dependencies above. Run the installer from the repository root.

```sh
./scripts/install-finch.sh
```

The installer places the tools in `~/.cargo/bin` and the matching native
runtime in `~/.cargo/lib` by default. Pass a prefix such as `"$HOME/.local"`
to install into another `bin` and `lib` pair. Before reporting success,
it compiles and runs `hello_42.finch` both as a single file and as a fresh
package outside the repository.

**After updating Finch**, rerun `./scripts/install-finch.sh`. The compiler
embeds the standard library. An older binary can miss a new function even
when you can see it in the source.

`cargo install --path crates/finch-pkg` also works. Cargo can only copy
executables, so the first native build then compiles the matching runtime
in the checkout you installed from. Keep that checkout in place, or use
the installer to put a copy of the runtime beside the tools.

The compiler and its runtime must come from the same sources. Each holds a
stamp of the runtime's sources, and the compiler compares the two before it
links. During automatic lookup it skips a runtime with another stamp. In
the compiler repository it then builds a new one with Cargo. If the
repository has changed since the compiler was built, it asks you to build
both again.

An explicit `--runtime-lib` or `FINCH_RT_LIB` takes precedence. A file from
other sources is an error, and the message names the file and the command
that repairs it. Run `finchc --version --verbose` to see the stamp of a
compiler. To compare two versions on purpose, set
`FINCH_ALLOW_OTHER_RUNTIME=1`. It applies only to a file that you name.

Verify that `finch` is on your `PATH`:

```sh
command -v finch finchc
finch --version
finch help
```

> **Tip:** If you prefer not to install binaries globally while working inside the repository, you can replace `finch` with `cargo run -p finch-pkg --` and `finchc` with `cargo run -p finchc --`.

### Building a native program for Linux

Linux uses `io_uring` when the kernel permits it. If ring setup is
unavailable or denied (`ENOSYS` or `EPERM`), sockets use `epoll` and
file calls can run on the blocking worker pool.

To build and test the Linux x64 archive on a host with Docker and
`linux/amd64` support, run `./scripts/test-linux-x64-docker.sh` from a
checkout. It fetches Cargo dependencies, then builds and tests with
network access disabled. The archive and checksum appear in `target/dist/`.
The host tools do not change.

For a native build, compile `finchc` and `finch-rt` on the target machine
and run `target/debug/finchc run examples/actor_and_locks.finch`. If the
compiler host and target have different CPU architectures, build the
compiler with the `cross-compile` feature to enable both code generators.
The runtime and system libraries still have to match the target.

For example, on a Linux arm64 host with the GNU x64 cross toolchain
and the x64 system libraries installed, run these commands from the
repository root.

```sh
rustup target add x86_64-unknown-linux-gnu
cargo build -p finchc --features cross-compile
CC_x86_64_unknown_linux_gnu=x86_64-linux-gnu-gcc \
CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER=x86_64-linux-gnu-gcc \
    cargo build -p finch-rt --target x86_64-unknown-linux-gnu
CC=x86_64-linux-gnu-gcc target/debug/finchc build \
    examples/actor_and_locks.finch --target linux-x64 \
    --runtime-lib target/x86_64-unknown-linux-gnu/debug/libfinch_rt.a \
    -o target/actor_and_locks-x64
```

Run the resulting executable on Linux x64. Finch accepts `linux-x64`,
`linux-arm64` and `macos-arm64`. Cargo, Rust and the cross linker still
use their platform triples. For Linux arm64 the triple is
`aarch64-unknown-linux-gnu`. macOS arm64 uses `aarch64-apple-darwin`.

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

An executable needs a non-generic `func main()` in its root module.
New packages put it in `src/main.finch`. Finch chooses the version with
no parameters, even if you also define a helper named `main` with an
argument. Read command-line arguments with [`process.args()`](api/process.md).
For a command that can fail, see [returning an error from
`main`](error-handling.md#returning-an-error-from-main).

An ordinary `func main()` exits with status zero. Return an `Int` to
choose a status explicitly. Finch also accepts other 32-bit and 64-bit
integer types as status codes. Apart from these integers and `Result`,
the runtime discards the value returned by `main()` and exits with
status zero. The value gets the same cleanup as any other discarded
return value.

**Reject** a program whose only candidate is `func main(_ n: Int)`.
The runtime has no value to supply for `n`. An imported module's
`main` cannot stand in for the program's own entry point.

`print` is one of the five functions in the Finch prelude (`print`,
`assert`, `precondition`, `scoped`, and `withScope`), so no `import`
is required.

## Running, checking, and building

From inside `hello_finch/`, build and run your program:

```sh
finch run
```

```text
Hello, Finch!
```

To put variables and numbers in that greeting, see
[Using `print` and f-strings](printing-and-formatting.md).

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
| `finch add` | Adds packages from a [git repository](modules-and-workspaces.md#packages-from-a-git-repository) to `finch.toml` |
| `finch update` | Uses a newer commit of such a repository |
| `finch fetch` | Downloads the [git repositories](modules-and-workspaces.md#packages-from-a-git-repository) in `finch.toml` and the Rust crates, and writes `finch.lock` and `finch-rust.lock` |
| `finch tree` | Displays the package's Finch and Rust dependency graph |
| `finch clean` | Removes `target/` and cached build artifacts |

Errors and warnings go to standard error. On a terminal they are coloured,
in `finch check` and in a build alike. They are plain text when standard
error is a pipe or a file, and when `NO_COLOR` is set.

Try building a standalone release executable and running it directly:

```sh
finch build --release
./target/release/hello_finch
```

The produced binary links the Finch runtime statically and has no dependency on `finch`, `finchc`, or `cargo` at runtime. It contains
only the parts of the runtime that the program can reach.

## Adding a quick test and formatting

Edit `src/main.finch` to add a helper function and a unit test marked with `@Test`:

```finch
func greeting(for name: String) -> String {
    f"Hello, {name}!"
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
finchc run examples/command_pipeline.finch

# Compile a single file to a specific standalone executable
finchc build examples/travel_quote.finch -o /tmp/travel_quote
/tmp/travel_quote

# Type-check a single file without linking
finchc check examples/travel_quote.finch

# Run @Test functions in a single file
finchc test examples/collections_and_traits.finch
```

The first program prints `42`. The pipeline deliberately catches a failed
stage to show how to check every command. The [examples directory](https://github.com/withzombies/finch-lang/tree/main/examples)
lists the inputs and expected results for the other programs.

## A terminal app with a Rust dependency

In `examples/finch_agent`, Finch owns the conversation, HTTP requests,
JSON decoding and file edits. Its local `console` library selects a
function from Crossterm and wraps a Ratatui screen. Follow the imports
in [Designing a Finch API over Rust](rust-libraries.md).

```sh
cd examples/finch_agent
finch test
finch run -- /path/to/a/disposable/project
```

Tests use an in-memory project. Running the app needs an interactive
terminal and an exported `OPENROUTER_API_KEY`. Prompts and approved
file contents go to OpenRouter and calls can incur charges. See
`examples/finch_agent/README.md` for a first conversation and the
review controls.

## Working with a coding agent

An agent that knows Swift tends to write Swift. The repository includes a
[skill](https://github.com/withzombies/finch-lang/tree/main/skills/finch)
with the differences, the sharing rules and the commands to check its work.
Copy the directory into the place your agent loads skills from. For
Claude Code, run this in your project with the path to your Finch checkout.

```sh
mkdir -p .claude/skills
cp -R /path/to/finch-lang/skills/finch .claude/skills/
```

With the toolchain running, compare Finch with your current language in [Coming from Swift, Go, Ruby, or Python](coming-from.md), dive into the language fundamentals in [Variables, Types, and Control Flow](basics.md), or jump straight into a real multi-module CLI in [Project: Building a Concurrent Website Archiver](projects/website-archiver.md).
