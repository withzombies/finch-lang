# `finch-runtime`

An optional Rust SDK for a crate called from Finch. The final Finch
executable supplies the scheduler hooks from [`finch-rt`](../finch-rt/README.md).
A plain Rust future can be imported without this dependency. Reach for the
SDK when a Rust adapter needs a Finch timer, cancellation or blocking work.

| API | Use |
| --- | --- |
| `sleep`, `yield_now` | Give the worker back while waiting, or allow another poll. |
| `TaskGroup::spawn` and `join` | Drive several local futures together within one call. |
| `blocking` | Run an owned job on the blocking pool. |
| `read` | Read a file using an owned path. |
| `is_cancelled` | Check whether the caller requested cancellation. |

A pending future can borrow from the call and is dropped on its owning
worker. A blocking job can outlive the cancelled call. Move the data it
needs into the job. Keep polling and destruction short. See the
[`finch-runtime` chapter](../../guide/src/rust-runtime.md) for a project
you can run, including the Cargo dependency and its Finch caller.
For a Rust library that calls back on a worker thread, see
[closures and callbacks](../../guide/src/rust-closures.md).

From the Finch workspace, run `cargo doc --no-deps -p finch-runtime --open`
for the Rust API reference. Run the adapter from a Finch executable so it
has access to its calling task.

[The public API](src/lib.rs) uses [requests](src/request.rs) to communicate
with the host. [Task groups](src/group.rs) manage local futures. The
[SDK fixture](../../stress/rust_callbacks/sdk/callbacks/README.md) checks
the generated bridge and actual runtime together.

```sh
cargo test --locked -p finch-runtime
cargo build --locked -p finch-rt
cargo test --locked -p finch-pkg --test rust_callbacks sdk_timers
```
