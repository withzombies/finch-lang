# `callbacks` for moving a callback ticket

[`Ticket`](src/lib.rs) turns a one-shot Rust callback into a request and
reply. The [Finch program](../src/main.finch) moves a ticket to a task,
handles the request and checks the reply. It also abandons a ticket to
ensure the waiting worker can finish.

[The binding](../finch.toml) identifies the operations that can wait
and the type that may cross threads. Follow the mutable receiver and
the transferred ownership together. A sender must lose access through
its old aliases when another task takes the ticket.

Run from the repository root. The [integration harness](../../../../crates/finch-pkg/tests/rust_callbacks.rs)
builds the Finch caller in both debug and release modes. Each run
should print `callbacks drained: 1`.

```sh
cargo build --locked -p finch-rt
cargo test --locked -p finch-pkg --test rust_callbacks callback_data_survives
```
