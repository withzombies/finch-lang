# `finch-mir`

Lower type-checked Finch into a control-flow graph. This mid-level
intermediate representation (MIR) makes ownership changes, task handoff
and scope cleanup visible to the [interpreter](../finch-interp/README.md)
and the [native backend](../finch-codegen/README.md).

Start with [`lower_typed_package`](src/lower_hir/). The [builder](src/builder.rs)
constructs blocks and exits, with the templates for [`scoped`](src/builder/scoped.rs)
and [`par let`](src/builder/par_let.rs) beside it. [Passes](src/passes/) can eliminate cursor
allocations, insert retain and release operations, and publish shared data
before a child can access it. The [verifier](src/verify.rs) checks the
result, including the facts that must hold on every incoming path.
It also compares each [runtime call](src/verify/calls.rs) with the signature
of the Rust function. The [plan](src/runtime_plan.rs) of a call says what
codegen adds to its arguments.

Where to look in `src/lower_hir`:

| File | What it holds |
| --- | --- |
| [roots.rs](src/lower_hir/roots.rs), [harness.rs](src/lower_hir/harness.rs) | The functions that lowering starts from, and the entry of a test program |
| [monomorphize.rs](src/lower_hir/monomorphize.rs) | The worklist of concrete functions, and adapters |
| [conformances.rs](src/lower_hir/conformances.rs), [synthesized.rs](src/lower_hir/synthesized.rs) | The implementation that a type uses, and trait methods that the compiler writes |
| [fn_lower.rs](src/lower_hir/fn_lower.rs) | The state of one function, its blocks and `return` |
| [cleanup.rs](src/lower_hir/cleanup.rs) | Scope exits and cancellation edges |
| [locals.rs](src/lower_hir/locals.rs), [init_self.rs](src/lower_hir/init_self.rs) | The storage of variables and captures, and the fields of an explicit `init` |
| [expr.rs](src/lower_hir/expr.rs), [stmt.rs](src/lower_hir/stmt.rs) | Expressions with their operators, and statements |
| [calls.rs](src/lower_hir/calls.rs), [reads.rs](src/lower_hir/reads.rs) | Calls with their arguments, and reads of fields, properties and elements |

```sh
finchc dump-mir examples/scoped_copy.finch
cargo test --locked -p finch-mir
cargo test --locked -p finchc --test mir_interpreter
```

For a change to early returns, follow the normal and failure edges through
the same scope. Check which values are live at the join and which cleanup
actions still run. Pair a [lowering test](tests/lower_hir_tests.rs) with a
[malformed graph](tests/verifier_negative.rs) the verifier must reject.
Use a runnable test to check what the user can observe. See
[iteration](../../guide/src/strings-and-collections.md) and
[scope cleanup](../../guide/src/actors-locks-and-cleanup.md).
