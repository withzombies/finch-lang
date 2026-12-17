# Lowering MIR to Cranelift

*Backend design from exchanges 40–41, 44, 53–55, and 62–63.* On
**macOS arm64**, `finch-codegen` emits Mach-O host objects in process
using Cranelift (`cranelift-object`) and links them against `libfinch_rt.a`
and any generated Rust interop static libraries. Keep the type checker,
collector policy, and task semantics independent of the backend. Linux
arm64 and Linux x86-64 object emission and comparative backend
measurements remain open.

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

## Two-tier calling convention and three-exit calls

On **macOS arm64**, `finch-codegen` implements a **two-tier calling
convention** (`FuncAbiMode`) chosen per MIR function:

- **`Direct` (infallible, non-cancellable leaf functions).** Functions with
  `!is_cancellable && error_ty.is_none()` use direct scalar register
  returns (or an implicit leading `sret` pointer for memory-represented
  aggregates) with zero outcome-record overhead.
- **`ThreeExit` (fallible or cancellable Finch functions and all closures).**
  Functions with `is_cancellable || error_ty.is_some()` — and all indirect
  closure/witness calls — take a leading `outcome_ptr: *mut OutcomeHeader`
  and return `status: u8` (`CallStatus`: `0 = Ok`, `1 = Err`, `2 = Cancel`):
  `(outcome_ptr, ...args) -> u8`.

The 16-byte `#[repr(C)]` `OutcomeHeader` (defined in `finch-abi`) sits
immediately before the `max(ret_size, err_size)` payload area:

```text
OutcomeHeader (16 bytes, 8-byte aligned):
  offset 0: status: u8          // 0 = Ok, 1 = Err, 2 = Cancel
  offset 1: flags: u8           // bit 0: TARGETED_CANCEL, bit 1: PAYLOAD_INITIALIZED
  offset 2: reserved: u16       // zero
  offset 4: payload_size: u32   // payload bytes following header
  offset 8: scope_id: u64       // failing scope ID for targeted `par let ...?` interruption (0 otherwise)
  offset 16: payload bytes...
```

Because macOS arm64 currently runs on fixed guarded stacks, callers
default to a 16-byte-aligned stack slot for `OutcomeHeader` (zero heap
allocation per call), while retaining an explicit heap-allocated mode
(`rt_outcome_new(payload_size)` / `rt_outcome_free(outcome)`) so a future
movable-stack experiment can avoid passing stack pointers across
suspensions.

```text
    // Stack-slot mode (default on fixed guarded stacks) or heap mode (`rt_outcome_new`):
    status = call format(outcome_ptr, prefix, name_copy)
    switch status -> ok, error, cancel, invalid
ok:     load success payload at outcome_ptr + 16, jump normal cleanup
error:  load error payload at outcome_ptr + 16, jump error cleanup
cancel: inspect OutcomeHeader.flags / scope_id, jump cancellation cleanup
invalid: trap
```

The generated C entry point `main(argc, argv) -> i32` invokes
`rt_runtime_main(argc, argv, __finch_entry_trampoline)` to boot the M:N
runtime and execute Finch's `main` on the root green thread (with a
`DirectMain` mode available for minimal non-scheduler fixtures). Any
invalid `CallStatus` byte outside `{0, 1, 2}` traps immediately.

For a [`scoped` body](mir.md#scoped-operations), route all three valid
outcomes through the armed `onExit` action after draining dependent
tasks. Keep the pending value or cancellation status live across that
call. A cancellation before acquisition hands off has no armed action.
Verify this distinction in the generated branches. The backend needs
no special handling of argument labels.

## Two-word boxed existentials and unboxing witness thunks

For erased trait values (`any Trait` and `any Trait & Send`), macOS arm64
codegen implements a **2-word boxed existential** (`ExistentialBox`,
16 bytes in `finch-abi`):

```text
ExistentialBox {
    payload: *mut ObjHeader,        // ARC-managed heap object (boxed struct/enum OR class instance)
    witness: *const WitnessTable,   // static read-only conformance descriptor
}
```

Each static 32-byte `WitnessTable` (`{ type_desc, trait_id, method_count,
methods }`) points to a `2 * method_count` read-only function pointer array:

- Slots `0..N` hold the raw monomorphized method pointers for direct
  witness calls.
- Slots `N..2*N` hold compiler-generated uniform `ThreeExit` **unboxing
  thunks** with signature `(outcome_ptr, payload_obj_ptr, user_args...) -> u8`.

When an `any Trait` method is called dynamically, the caller loads slot
`N + slot` from `witness->methods` and calls it uniformly without knowing
whether the concrete receiver is a boxed value type (`struct`/`enum`) or
an identity `class` instance, or whether the target method uses `Direct`
or `ThreeExit` ABI. Inside the thunk, a `class` receiver simply retains
and forwards `payload_obj_ptr`; a boxed value type reads and retains its
unboxed payload from `payload_obj_ptr + box_layout.payload_offset` (or
copies memory-represented structs into a local slot) before invoking the
concrete method and writing any `Direct` return value into `outcome_ptr + 16`.
Keeping every existential to two words avoids inline buffer tagging and
reuses ARC descriptors directly; the [four-word inline existential
buffer](conformance.md#the-four-word-existential-experiment) remains an
open optimization experiment to measure once real workloads exist.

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
