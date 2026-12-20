# `callbacks` for borrowing across a pending Rust future

The [Rust adapter](src/lib.rs) returns futures that borrow strings and
byte slices. `Local` contains an `Rc` and stays on its original worker.
[The manifest](../finch.toml) relies on automatic async export detection.

The [Finch caller](../src/main.finch) exercises a pending call, cancellation
and a late wakeup. The pending future must be dropped while its borrowed
inputs are still valid. Check the borrow and drop counters if this test
fails. See [polling and cancellation](../../../../guide/src/rust-futures.md).

Run from the repository root. The [integration harness](../../../../crates/finch-pkg/tests/rust_callbacks.rs)
builds the Finch caller in both debug and release modes. Each run
should print `futures drained: 1`.

```sh
cargo build --locked -p finch-rt
cargo test --locked -p finch-pkg --test rust_callbacks polls_non_send_futures
```
