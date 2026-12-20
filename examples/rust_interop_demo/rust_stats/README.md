# `rust_stats`

A small Rust library for the [Finch interop demo](../README.md).
[The parent manifest](../finch.toml) selects four exports and makes
them available to Finch as the `stats` module.

| Rust | Finch | What it demonstrates |
| --- | --- | --- |
| `weighted_sum` | `stats.weightedSum(10, 4, 8)` | Three integer arguments retain their order. The result is `42`. |
| `Accumulator::new` | `stats.Accumulator.new(10)` | Create an opaque Rust-owned value. |
| `Accumulator::push` | `acc.push(12)` | Mutate one instance through a method. |
| `Accumulator::total` | `acc.total()` | Read the updated value through a shared receiver. |

The other public items in [the Rust source](src/lib.rs) are intentionally
absent from the export list. Compare it with the [Finch calls](../src/main.finch)
to see which names the package exposes.

From the repository root, run the client and its two checks.

```sh
finch run --manifest-path examples/rust_interop_demo/finch.toml
finch test --manifest-path examples/rust_interop_demo/finch.toml
```

See [Rust interop](../../../guide/src/json-and-rust-interop.md) for conversions
and [`finch-bindgen`](../../../crates/finch-bindgen/README.md) for wrapper generation.
