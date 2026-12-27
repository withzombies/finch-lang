# `finch-codegen`

Compile [verified MIR](../finch-mir/README.md) into native object code
with Cranelift and link it to the [Finch runtime](../finch-rt/README.md).

The [library](src/lib.rs) exposes `compile_verified` and the CLIF dump
helpers. [Layout](src/layout.rs) decides where fields and enum payloads
live. [ABI lowering](src/abi.rs) passes arguments and results. [Descriptors](src/descriptors.rs)
provide runtime type information. [Instruction lowering](src/lower/)
translates blocks, and the [linker](src/link.rs) combines objects and
archives for the selected [target](src/isa.rs).

[Stack checks](src/lower/stack.rs) use Cranelift's final frame layout.
A call with a known small upper bound can share its caller's check.
The remaining entries check for space before the body allocates its
frame. On a new [segment](../finch-rt/src/sched/segments.rs), an adapter
reads arguments from the caller and writes back the result.

One thread lowers the functions while [others](src/lower/workers.rs)
verify and compile them. The results go to the [object file](src/lower/code_module.rs)
in the order of the functions. Its bytes are the same with any number of
threads. Builds at the same time in one process share the cores.
`CodegenOptions::with_threads` sets a fixed number instead.

Every build verifies the IR of each function once. A debug build of the
compiler also runs Cranelift's verifier after each of its passes.

```sh
finchc dump-mir examples/hello_42.finch
finchc dump-clif examples/hello_42.finch
finchc run examples/hello_42.finch --no-cache
cargo build --locked -p finch-rt
cargo test --locked -p finch-codegen
```

Compare the two dumps to track a call or branch into Cranelift. A CLIF
snapshot helps explain the translation. [Native execution](tests/native_exec.rs)
checks the result that actually runs. For representation changes, also
review the [shared ABI](../finch-abi/README.md), run
[layout tests](tests/isa_layout_abi.rs) on the relevant targets and run
`./scripts/verify-unsafe.sh`.
