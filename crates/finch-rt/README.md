# `finch-rt`

The native runtime linked into a Finch executable. Cargo builds both a Rust
library and `libfinch_rt.a`. The separate [`finch-runtime`](../finch-runtime/README.md)
crate lets Rust adapters request services from this runtime.

## Follow a task

Start at [the scheduler](src/sched/). Finch schedules many green threads
on worker threads. A task that cannot make progress can park until an
event wakes it. [Scopes](src/scope/) coordinate children and cancellation.
[Sync](src/sync/) tracks waiting and ownership. [I/O](src/io/) connects
these mechanisms to the platform. See [green threads](../../guide/src/green-threads.md)
for the programmer's view.

Each task starts with a [guarded stack](src/sched/stack.rs).
[Segment handoff](src/sched/segments.rs) links extra space as needed.
A parked task owns the entire chain until its calls return. The worker
can reuse an empty segment. Use the [worker stack](src/sched/native.rs)
for synchronous operations with large native frames only when they can
finish without parking or invoking a suspending callback.

Checked arithmetic stops at an illegal instruction. The compiler lists each
one in a [table](../finch-abi/src/traps.rs), and a [signal handler](src/sched/traps.rs)
prints its cause and source line before the process ends.

For a lifetime problem, follow the [ARC operations](src/arc/),
[copy-on-write collections](src/collections/) and
[shared object layouts](../finch-abi/README.md). Native standard library
entry points live in [batteries](src/batteries/) and
[system adapters](src/batteries_sys/).

## Build and check

```sh
cargo build --locked -p finch-rt
cargo test --locked -p finch-rt
./scripts/verify-unsafe.sh
```

After an edit, build the compiler together with the archive. It refuses a
runtime from [other sources](../finch-stamp/README.md). To try the local
build, run `cargo build --locked -p finchc -p finch-rt` and pass
`--runtime-lib target/debug/libfinch_rt.a` to `target/debug/finchc run`.

For any new unsafe operation, document the invariant with `// SAFETY:`,
link it to a bounded harness with `// KANI: proof_…` and exercise the
production operation using [Miri tests](tests/miri_and_model_check.rs)
and [Kani harnesses](src/kani_proofs/). The [coverage test](tests/unsafe_kani_coverage.rs)
checks each operation separately. Use the
[entry audit](../../docs/verification-report.md#does-the-proof-enter-the-operation)
to see whether a named proof runs the operation. Then change the operation
in a temporary copy and check that the intended assertion fails.
