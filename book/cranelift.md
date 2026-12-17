# Lowering MIR to Cranelift

*Backend design from exchanges 40–41, 44, 53–55, and 62–63.* Emit a host
object in process. Keep the type checker, collector policy, and task
semantics independent of the backend. The following listings are lowering
sketches. They describe expected instructions and edges. The Finch ABI
remains open.

## One module per compilation unit

1. Select the host ISA with `cranelift-native`. Get the pointer type,
   endianness, and platform calling convention from the target. Keep
   the Cranelift crates on a matching version.
2. Construct a [Cranelift ObjectModule](https://docs.rs/cranelift-object/0.130.0/cranelift_object/struct.ObjectModule.html).
   Declare runtime imports, Finch definitions, and the C entry symbol.
   Store a map from Finch IDs to module function and data IDs.
3. Build one function at a time. Import its callees and data references
   into that function. A module ID and a function-local reference are
   different namespaces. Use relocations for symbol addresses in code
   and descriptor tables.
4. Finalize and verify each function before `define_function`. Finish the
   object, emit bytes to a temporary file, and invoke the platform linker
   driver with the Rust archive and native dependencies. Install the
   output only after successful linking.

## Value and block mapping

| MIR | Cranelift plan |
| --- | --- |
| `Int`, `Bool` | `i64`, canonical 0 or 1 in `i8` internally |
| Class or buffer handle | One target pointer. Empty buffer is a distinguished representation. |
| Struct or enum | Split small values into lanes using a shared layout description. Box large values initially. |
| Mutable slot | One frontend variable per scalar lane. Use SSA values directly for temporaries. |
| `SwitchInt` | Conditional branches or a switch over a checked discriminant. |
| `RcDec` | Direct call to the selected cyclic or acyclic release helper. |
| Witness method | Load a typed method address and use an indirect call with the matching signature. |
| Foreign call | Invoke a generated ABI wrapper through the [stack bridge](ffi.md). |

Create a block per MIR block and extra blocks for guards. Bind entry
parameters from the signature. Use `def_var` on assignment and `use_var`
on read. The [frontend builder](https://docs.rs/cranelift-frontend/latest/cranelift_frontend/struct.FunctionBuilder.html)
can create block parameters when definitions meet. Seal a block only after
all predecessors exist. A loop header must wait for its back edge.
Starting with `seal_all_blocks` after building the entire function is fine.

For the [first executable](compiler.md), the desired shape is small.

```text
add(i64, i64) -> i64
block0(a, b):
    sum, overflow = sadd_overflow a, b
    trapnz overflow, integer_overflow
    return sum

finch_main():
    x = iconst.i64 19
    y = iconst.i64 23
    answer = call add(x, y)
    call rt_print_i64(answer)
    return
```

Use [signed addition with overflow](https://docs.rs/cranelift-codegen/0.130.0/cranelift_codegen/ir/trait.InstBuilder.html#method.sadd_overflow)
so a debug and a release build agree. The generated platform `main`
calls `finch_main` and returns a C status. Keep these symbols distinct.

For explicit `&+`, `&-`, and `&*`, emit arithmetic at the operand
width and keep the low bits. Compare the generated IR with the checked
versions. At an overflowing input, ordinary addition must trap and
wrapping addition must return the same value as the constant evaluator.

## An array cursor as a loop

After [scalar replacement in MIR](mir.md#cursor-placement), a loop
summing an existing `[Int]` can arrive at Cranelift with only a snapshot,
a length, an index, and a running total. Use the following control-flow
sketch as an optimization target.

```text
entry:
    snapshot = acquire_array(input)
    length = count(snapshot)
    jump header(0, 0)
header(index, total):
    if index >= length jump done(total)
    item = load_element(snapshot, index)
    next = index + 1
    sum = checked_add(total, item)
    poll_or_cancel(cancel)
    jump header(next, sum)
done(value):
    release_array(snapshot)
    return value
cancel:
    release_array(snapshot)
    propagate_cancel
```

The index starts at zero and advances only below the representable
length. Preserve checked addition for the user sum. Verify the optimized
loop contains no cursor allocation, cursor retain or release, indirect
step call or traversal scope setup. The array factory ignores the
scope. Snapshot ownership can still require an entry retain and
exit release. Enforce this target in the Finch lowering before relying
on backend instruction selection.

## A later call with three exits

For a first experiment with cancellable functions, pass an explicit task
pointer and an owned heap outcome record. The callee returns a small
status and initializes only the matching payload. A stack address passed
as an out pointer across a suspension would complicate future relocation.
Keep the scalar fast path above for the first non-suspending subset.

```text
    result = call rt_outcome_new(layout)
    status = call format(task, result, prefix, name_copy)
    switch status -> ok, error, cancel, invalid
ok:     take success payload, free empty record, jump normal cleanup
error:  take error payload, free empty record, jump error cleanup
cancel: free empty record, jump cancellation cleanup
invalid: trap
```

Use a versioned contract for who allocates, takes, and releases the
payload. A subsequent experiment can return status and small values in
registers. Measure allocation cost before adopting this ABI broadly.

For a [`scoped` body](mir.md#scoped-operations), route all three valid
outcomes through the armed `onExit` action after draining dependent
tasks. Keep the pending value or cancellation status live across that
call. A cancellation before acquisition hands off has no armed action.
Verify this distinction in the generated branches. The backend needs
no special handling of argument labels.

## Lowering a conditional drain

Lower every `FlushSuspects` selected by [MIR](handoff.md#site-selection-in-mir).
An acyclic payload can still require a drain to retire incoming claims.
First call an infallible runtime helper with the guard
inside it. The following expansion exposes the fast path if measurements
justify sharing task layout offsets with codegen.

```text
prepare:
    pending = load.u8 task + COLLECTOR_PENDING
    brif pending, sweep, publish
sweep:
    call rt_collect_cycles(task)
    jump prepare
publish:
    call rt_make_shared_leaves(task, msg, descriptor)
    status = call rt_channel_send(task, queue, msg)
    jump dispatch(status)
```

`COLLECTOR_PENDING` must cover every source of collector work including
pending destruction. The task owns this field exclusively. Neither the
load nor object header loads may be marked invariant across effectful
calls. Runtime imports need exact signatures and clobber conventions.
Initially keep reference count arithmetic, task switches, and atomic
operations inside Rust helpers.

## Stack checks are an independent backend experiment

A check inserted in an ordinary MIR entry block may run after a native
prologue already allocated the frame. Measure emitted machine code on
each target. Determine where final frame size, spills, argument areas,
stack probes, and reserved registers become known. Require a pre-frame
check or guarded fixed stacks with valid probing. Neither a special MIR
local nor an arbitrary callee-saved register automatically reserves a
machine register. See [stack growth](workers.md).

**Tests.** Snapshot normalized control flow for arithmetic overflow, a
diamond requiring a block argument, a loop with a back edge, a witness
call, and two sends differing only in `reaches_cycle`. Also compare
two sends of the same acyclic buffer type with and without a required
incoming release. Verify imported
symbol names and relocations in the object. Execute success, error, and
cancellation paths against a counting runtime before optimizing them.
