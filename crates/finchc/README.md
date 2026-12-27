# `finchc`

Compile a Finch file, run it, or inspect the compiler's intermediate
representations. For a multi-package workspace, use [`finch`](../finch-pkg/README.md).

## Follow a program through the compiler

After [installing Finch](../../guide/src/getting-started.md), run these
commands from the repository root. [The input](../../examples/hello_42.finch)
computes `42`.

```sh
src=examples/hello_42.finch
finchc check "$src"
finchc run "$src"
finchc build "$src" -o target/answer
./target/answer
```

Use `--release` for optimized output and `--` before your program's
arguments. Every run compiles from source: `finchc` keeps no cache of
checked modules. `finchc check --target linux-x64 "$src"`
checks the Linux branches without requiring a Linux linker.

| Command | What to look for |
| --- | --- |
| `finchc dump-ast "$src"` | [Syntax](../finch-syntax/README.md) and source locations |
| `finchc dump-hir "$src"` | [Resolved types](../finch-sema/README.md), bindings and selected calls |
| `finchc dump-mir "$src"` | [Basic blocks](../finch-mir/README.md), control flow and ownership operations |
| `finchc interpret "$src" --compare` | [Checked execution](../finch-interp/README.md) before and after optimization |
| `finchc dump-clif "$src"` | [Cranelift IR](../finch-codegen/README.md) before machine code |

## Tests and documentation

```sh
finchc test stdlib/regex
finchc lint --extended stdlib/regex
finchc doctest guide/src --run --extended --deny-warnings
```

The [doctest driver](src/doctest/mod.rs) maps errors back to the original
Markdown or commented source example. [Standard library documentation](src/stdlib_docs/)
is built from Finch declarations, examples, and native exports. Use
`mdbook build` from the repository root to see the rendered reference.

## Native builds

The [driver](src/driver.rs) invokes the [backend](src/backend.rs).
The [runtime locator](src/runtime_locator.rs) first honors `--runtime-lib`,
then `FINCH_RT_LIB`, then installed or development layouts. After `cargo
install`, it falls back to the checkout that built the compiler. It accepts
only a runtime with the compiler's own [source stamp](../finch-stamp/README.md).
A missing or different explicit override fails the build with the command
that repairs it. An edit in `finch-rt`, `finch-abi`, `finch-exports`,
`finch-text`, the workspace's `Cargo.toml` or `Cargo.lock` changes the
stamp, so build `finchc` again along with the runtime.

```sh
cargo build --locked -p finchc -p finch-rt
cargo test --locked -p finchc
```
