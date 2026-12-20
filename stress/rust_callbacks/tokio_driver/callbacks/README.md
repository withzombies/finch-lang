# `callbacks` for borrowing a Tokio driver

Some futures expect a Tokio context. [This package](../finch.toml) uses
`runtime = "tokio"` to make that choice explicit. The [Rust side](src/lib.rs)
provides a timer, context checks and a pending future with a drop counter.

The [Finch caller](../src/main.finch) cancels the pending call, checks that
it was dropped once, and verifies that the Tokio context is gone before
Finch resumes. A second call doubles `21`. See [the Tokio guide](../../../../guide/src/rust-futures.md#when-the-crate-needs-tokio).

The integration test is ignored by default because it builds offline and
needs the Tokio dependencies in the local Cargo cache.

Run from the repository root. The [integration harness](../../../../crates/finch-pkg/tests/rust_callbacks.rs)
builds the Finch caller in both debug and release modes. Each run
should print `42`.

```sh
cargo build --locked -p finch-rt
cargo test --locked -p finch-pkg --test rust_callbacks tokio_is_entered -- --ignored
```
