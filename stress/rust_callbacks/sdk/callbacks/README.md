# `callbacks` for using the Finch scheduler from Rust

The [Rust adapter](src/lib.rs) uses [`finch-runtime`](../../../../crates/finch-runtime/README.md)
to run local futures, wait on timers and submit owned jobs to the blocking
pool. The built executable supplies the host functions.

The [Finch caller](../src/main.finch) cancels a pending timer and then
a job that has already started. Cancellation can drop the future while
owned work finishes on another thread. Watch the completion counter
and which worker resumes the caller. See [the selected exports](../finch.toml).

See the [`finch-runtime` chapter](../../../../guide/src/rust-runtime.md) for a complete adapter and its Finch caller.

Run from the repository root. The [integration harness](../../../../crates/finch-pkg/tests/rust_callbacks.rs)
builds the Finch caller in both debug and release modes. Each run
should print `SDK drained: 1`.

```sh
cargo build --locked -p finch-rt
cargo test --locked -p finch-pkg --test rust_callbacks sdk_timers_and_owned_jobs
```
