# `finch-bindgen`

Expose selected Rust APIs to Finch through generated wrappers. The
[interop guide](../../guide/src/rust-interop.md) describes the
manifest format. A small working package is [`rust_interop_demo`](../../examples/rust_interop_demo/finch.toml).

```sh
finch run --manifest-path examples/rust_interop_demo/finch.toml
finch test --manifest-path examples/rust_interop_demo/finch.toml
```

Follow `weighted_sum` from [the Rust source](../../examples/rust_interop_demo/rust_stats/src/lib.rs)
to `stats.weightedSum` in [the Finch client](../../examples/rust_interop_demo/src/main.finch).
The manifest names the exported items. Its `[rust.*]` schema and rules
are in [`finch-project`](../finch-project/src/manifest.rs), and this crate
only generates wrappers from them. The [inventory](src/inventory.rs)
collects candidates, [naming](src/naming.rs) maps them to Finch, and
[the summary](src/summary.rs) records signatures for the compiler and
editor. [Shim generation](src/shim_gen.rs) emits the Rust adapter crate.

When exposing a handle, decide who owns it, how long a borrow lasts, whether
a call can block, and which thread can destroy it. For an async function,
see [Rust futures](../../guide/src/rust-futures.md), [polling](src/future_poll.rs)
and the optional [adapter SDK](../finch-runtime/README.md).

```sh
cargo test --locked -p finch-bindgen
cargo build --locked -p finch-rt
cargo test --locked -p finch-pkg --test rust_bridge --test rust_callbacks
```

For changes to the C ABI or unsafe operations, also run
`./scripts/verify-unsafe.sh` and extend the [shim tests](tests/miri_ffi_shims.rs).
