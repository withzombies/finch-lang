# `finch-interp`

Execute verified Finch MIR without loading a native executable. Use it to
narrow down a discrepancy between lowering, optimization and native execution.

```sh
finch interpret examples/hello_42.finch --stats
finch interpret examples/hello_42.finch --compare
finchc dump-mir examples/hello_42.finch
finchc run examples/hello_42.finch
```

The first program should print `42`. `--compare` runs baseline and optimized
MIR with the same assertion settings. `--trace` shows recent instructions.
Use `--steps` to bound a run and `--test --filter NAME` to focus on a test.

[`run`](src/lib.rs) consumes monomorphized MIR with reference counting
already explicit. The [machine](src/machine.rs) executes instructions
using [frames](src/frame.rs) and a [simulated heap](src/heap.rs). A Finch
reference identifies an allocation. The interpreter can therefore report
invalid accesses without dereferencing a host pointer.

The interpreter renders integer, float and text f-string fields using
[`finch-text`](../finch-text/README.md). A field that exceeds the interpreter's
byte budget stops execution at the field's source location.

The supported subset is single-task. Unsupported operations stop at the
relevant instruction. Use native tests for scheduling, system calls and
foreign code. Agreement between two interpreter runs only checks the
paths executed by those inputs.

```sh
cargo test --locked -p finch-interp --test checked_execution
cargo test --locked -p finchc --test mir_interpreter
```
