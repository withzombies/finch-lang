# `callbacks` for sharing an owned byte feed

[`Feed`](src/lib.rs) protects a receiver with a mutex. A Rust worker
pushes owned byte chunks. The [Finch program](../src/main.finch) lets
two tasks compete for the next item and checks the combined result.

[The binding](../finch.toml) lists `Feed` in `send_types` and `Feed::pull`
in `blocking`. The first choice lets Finch share the synchronized handle.
The second keeps a waiting receiver off the scheduling worker. A successful
read can still report end of input through the optional payload. The
test checks that the shared handle is destroyed once.

See the [one-reader and two-reader examples](../../../../guide/src/rust-closures.md#receive-several-events)
for the difference between an empty chunk and the end of the feed.

Run from the repository root. The [integration harness](../../../../crates/finch-pkg/tests/rust_callbacks.rs)
builds the Finch caller in both debug and release modes. Each run
should print `feeds drained: 1`.

```sh
cargo build --locked -p finch-rt
cargo test --locked -p finch-pkg --test rust_callbacks shared_callback_queue
```
