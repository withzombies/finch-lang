# Call Rust from Finch

This example calls a Rust function and keeps a Rust object alive across
several calls. It uses the local [rust_stats crate](rust_stats/src/lib.rs)
and has no third-party dependencies. You need Finch and a Rust toolchain
with Cargo to build it.

From this directory, run the package so Finch reads [finch.toml](finch.toml).
Opening `src/main.finch` as a standalone script skips the Rust import.

```sh
finch run
finch test
```

The program prints four lines, and the test command runs two checks.

```text
42
push1=22
push2=42
total=42
```

## Follow the two calculations

1. The manifest gives the crate the Finch name `stats` and lists four
   exports. Rust's `weighted_sum` becomes `stats.weightedSum` in
   [main.finch](src/main.finch). The first line is `10 + 2 * 4 + 3 * 8`.
2. `stats.Accumulator.new(10)` creates a Rust object and returns a handle.
   Calling `push` adds 12 and then 20. Rust keeps the object's fields
   private, so Finch reads the result through `total()`.

Try swapping 4 and 8 in the call in `main`. Only the first line changes,
from 42 to 38. The two calculations use separate state.

## Run the executable on its own

```sh
finch build --release
./target/release/rust_interop_demo
```

The executable includes the generated Rust wrapper. It can run without
Finch or Cargo installed. The [Rust interop chapter](../../guide/src/json-and-rust-interop.md#importing-rust-crates-via-finchtoml)
explains how to select exports and import third-party crates.
