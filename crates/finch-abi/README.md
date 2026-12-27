# `finch-abi`

This crate defines the binary contract shared by the [native backend](../finch-codegen/README.md),
[runtime](../finch-rt/README.md) and [Rust binding generator](../finch-bindgen/README.md).
Start at [the public exports](src/lib.rs) when a call compiles but its
arguments, ownership or return value look wrong at the boundary.

| Contract | Where to look |
| --- | --- |
| Architecture names, triples and object format | [Targets](src/target.rs) |
| Reference counts, object headers and type metadata | [Headers](src/header.rs) and [descriptors](src/descriptor.rs) |
| Runtime entry points and compiler-visible operations | [Symbols](src/symbols.rs) and [builtins](src/builtins.rs) |
| Call outcomes and polling an imported Rust future | [Status](src/status.rs) and [future ABI](src/future.rs) |

The rows of the runtime's functions in `src/symbols/exported.rs` and
`src/builtins/exported.rs` are [generated](../finch-exports/README.md) from
`finch-rt`. Only an operation that the compiler expands or replaces is
written by hand, because the runtime has no function for it.

Keep the producer and consumer of every layout in agreement. When changing
a field, check its size, alignment and offset at each end and rebuild
`libfinch_rt.a` alongside the compiler. Keep raw Rust layout and unwinding
behind the wrapper boundary.

```sh
cargo test --locked -p finch-abi
cargo test --locked -p finch-codegen --test isa_layout_abi
./scripts/verify-unsafe.sh
```

The [verification report](../../docs/verification-report.md) explains what
the runtime checks cover.
