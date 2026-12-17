# MIR, ownership, and cleanup paths

*Compiler design from exchanges 26, 34, 38, 50, and 54–57.* The mid-level
IR (MIR) is a graph of typed local slots. A mutable local keeps its identity
across branches. This lets the isolation checker talk about a source
binding and the cleanup pass ask whether its value is still initialized.
The [Cranelift lowering](cranelift.md) builds SSA later.

## Function schema

```text
Function   = symbol, signature, params, locals, scopes, blocks
LocalDecl  = type, ownership, isolation, source_span, scope
Scope      = parent, owned_locals, owned_resources, exit_action?, child_group?
Block      = statements*, terminator
Place      = LocalId followed by Projection*
Projection = Field(i) | ClassField(i) | Payload(tag, i) | Index(local)
Operand    = Const(value) | Copy(place) | Move(place)
Callee     = Direct(id) | Witness(table, slot) | Runtime(id) | Foreign(id)
```

Reserve `_0` for the return slot and `bb0` for entry. Number parameters
first after `_0`. Place projections need proof of the active variant or
a bounds check. Initially disallow partial moves from aliased storage.
A place describes access inside the compiler. There is no general
`AddrOf(Local)` that Finch code can retain across suspension.

## Operations and effects

| Class | Proposed forms |
| --- | --- |
| Expressions | `Use`, `Unary`, `Binary`, `Aggregate`, `AllocClass`, `Discriminant`, `IsUnique`, `BoxExistential` |
| Statements | `Assign`, `RcInc`, `RcDec(place, cyclic)`, `MakeShared`, `MakeSharedLeaves`, `FlushSuspects`, `StorageDead` |
| Branches | `Goto`, `SwitchInt`, `Return`, `PropagateError`, `PropagateCancel`, `Trap`, `Unreachable` |
| Calls | `Call(callee, args, dest, ok, error?, cancel?)` |
| Concurrency | `Spawn`, `Join`, `ChannelSend`, `ScopeDrain`, `Poll` lower to calls or branches with explicit effects. |

Keep operands flat. A statement completes in its block. A fallible,
cancellable, or parking operation is a terminator. An infallible collector
barrier may call the runtime but has no recoverable exit. A failing
allocation currently traps. Changing it to a recoverable error changes
the CFG. The destination of a call is initialized only on success.
Ownership of consumed arguments passes on entry to the callee.

A callee summary describes consumption, possible aliasing, publication,
failure, and cancellation. For ordinary Finch code assume a call may
park. These are compiler facts, with no `async` overload in source.
For unknown foreign code require a wrapper contract.

The cancellation edge also carries a [targeted interruption](tasks.md#runtime-records-and-lowering)
when a parallel child propagates an error. Preserve its scope identity
through helpers, including ones with no error return. Keep the exit
distinct from a local `Result` error. Only the target can take the
child's payload after draining. Mandatory cleanup runs on either path.

Check [initialization](construction.md#setting-a-private-let-once)
per stored field. At a control-flow join, a field is definitely set
if every incoming path sets it. A `let` may be initialized only if no
incoming path has set it. In a [generated struct initializer](construction.md#defaults-on-immutable-fields),
select the supplied argument or its default before the single field
write. In an explicit initializer, count declaration initializers
as writes before the body. Reject a read without definite initialization,
escape of a partial instance, or a successful exit with any field
missing. On cancellation use the actual initialized slots for cleanup.

Lower [struct `copy`](construction.md#synthesized-copy) to `Aggregate`.
Keep the receiver snapshot live across argument evaluation, including
any suspension. Move supplied temporaries into their field slots and
copy omitted fields from the snapshot using ordinary ownership rules.
Include private fields absent from the public signature. Their
declaration defaults run only during fresh construction.
An overridden field needs no extra retain for the result. For
`u = u.copy(name: readName()?)`, assign to `u` only on success. On
failure or cancellation, clean up initialized temporaries and leave the
old binding live for normal scope cleanup.

For [replacement](memory.md#what-cleanup-sees-during-assignment),
preserve the old claims in temporaries until all destination writes
are complete. End exclusive access before any displaced `RcDec`
can invoke a hook. A hook can access the destination through another
path. Never write back a stale temporary after the hook runs. Preserve
this order when splitting aggregates, reusing collection storage or
eliminating retains on self-assignment.

## Resource references and mutable captures

Lower a [file reference](resources.md) like any class reference.
Acquiring a second live claim requires a retain. A MIR `Move` can
relocate a claim when its old slot is dead. Never invalidate a live
source binding just because an ordinary assignment copied it. Keep
an explicit `close()` as a call on the shared instance. Each alias
still owes its normal release after close. Keep the initialized flags
for partial construction, failure, and cancellation.

For a [mutable capture](closures.md), record the identity of the slot,
all closures accessing it, and whether each can outlive this frame.
Apply [inferred callback use](closures.md#compiler-checks) to each
argument before deciding capture placement. Track lifetime separately
from concurrent invocation. A captured callback forwarded to a worker
can impose a sharing requirement on the enclosing function's caller.
Give escaping same-task aliases one shared environment slot. A parallel
read of a local binding takes a snapshot before admission. Reject a
parallel write or transfer of a closure already referencing a shared
mutable slot. Do this before inserting ARC so a retain cannot be mistaken
for permission to share.

## Cursor placement

Evaluate the [loop source](iteration.md#where-the-loop-scope-comes-from)
once, enter a fresh traversal scope and call `cursor(in:)` once with
that scope. The header calls `next()` and tests the outer optional.
Poll on the back edge. A `continue` keeps the cursor and scope alive.

Route exhaustion, `break`, `return`, `?` and cancellation through the
loop's cleanup edges. Preserve the outgoing value and control target
while cancelling and draining children. Handle cancellation during
cursor creation even if the factory started a child before it parked.
Release only initialized locals. Drop the loop's cursor claim once.
Never synthesize a close or mark a [retained cursor](iteration.md#single-pass-sources-and-resource-cleanup)
exhausted on `break`. Preserve its current position through every
alias. Keep the enclosing task scope alive.

Check scope escape before choosing storage. Start with the same
`AllocClass` as handwritten code. Elide traversal scope setup and
teardown only when the factory provably ignores it and no cleanup
depends on it. Preserve cancellation checks on the optimized path.

After specialization, inline the known factory and step into the caller
or use equivalent checked summaries. An allocation returned by a factory
can still be local to the consuming function. Start with concrete range
and array cursors. Before ARC expansion, follow aliases through copies,
projections, captures, and control-flow merges.

1. Replace an allocation with field locals when all uses can be rewritten
   and identity observations are preserved. Use the same locals for all
   aliases of that instance. Reset them on each entry into a nested loop.
   Keep the array snapshot alive through the last use and preserve its
   copy-on-write behavior. Release owned fields on every exit.
2. If an address is needed, try a fixed-size frame slot only for a
   bounded, nonescaping cursor with known accesses. Include its size
   and alignment in the [frame budget](workers.md#the-stack-growth-experiment).
   Never give a stack object to heap ARC, a cycle collector, a wait
   queue, or a foreign callback. Use heap storage if a callee might
   retain the address or require a heap header.
3. Otherwise keep the original heap allocation. Decide before the first
   use. Avoid moving an observable class instance between representations
   partway through a loop.

Parking preserves live locals on the task's fixed stack. A suspended
loop body alone does not force a heap cursor. Keep scheduler registrations
in stable runtime storage. If stacks become movable, require relocation
proof for every live frame address or disable address-based placement.
Verify that optimized and baseline paths retain the same polls, cleanup
obligations, and observable identity.

## Pass order and a worked example

1. Resolve names and types. Check exhaustiveness. Lower left-to-right
   evaluation and matches to blocks. Materialize captures, first-read
   joins, lexical scope exits, and scoped resource uses.
2. Compute definite initialization and isolation to a fixed point. Include
   normal, error, cancellation, and loop edges. Diagnose using spans
   from both the invalid use and the earlier transfer.
3. Choose eligible local representations, then expand ownership
   operations. Materialize drop flags when incoming paths
   disagree about initialization. Generate shared cleanup blocks keyed by
   scope, armed exit actions, live owners, and pending outcome.
4. Insert [publication barriers](handoff.md) using concrete layout facts,
   including witness calls for unknown payloads. Verify ownership and
   barrier ordering. Recheck after optimizations.

```finch
func decorate(_ name: String) -> Result<String, FormatError> {
    let prefix = "Hello, "
    return format(prefix: prefix, name: name)
}
```

Here the three-way call is an optional ABI lowering of a directly
forwarded `Result`. Its error exit constructs the caller's `.err` and
returns it. For a result inspected locally, keep both variants as data
and branch with `SwitchInt`. The IR does not require throwing syntax.

Assume an owned `name`, a materialized owned literal, and two consumed
arguments. Here `Copy` in elaborated MIR copies bits. The adjacent
`RcInc` supplies the additional claim. A high-level copy before this
pass implies both operations.

```text
bb0:
    _2 = StringLiteral("Hello, ")
    RcInc(_1)
    _3 = Copy(_1)
    Call format(Move(_2), Move(_3)) -> _0, bb1, bb2, bb3
bb1:
    RcDec(_1, false)
    Return Move(_0)
bb2:
    RcDec(_1, false)
    PropagateError
bb3:
    RcDec(_1, false)
    PropagateCancel
```

Neither `_2` nor `_3` is released again in the caller. The callee owns them
even if cancelled at entry. If `_1` has no further uses, replace the retain
and temporary with `Move(_1)` and remove the three corresponding releases.
A later use of `name` blocks that optimization. For a borrowed argument
the caller instead keeps an owner alive across the entire call, including
suspension. Never infer borrowing from the success path alone.

## Lowering a parallel initializer

For `par let x = f()?`, lower the result check into the child entry
thunk. On `.ok`, publish the payload through the usual completion path.
On `.err`, immediately signal the scope to cancel siblings and wake the
parent, then finish the [child cleanup and handoff](tasks.md). Moving
this check to the parent's first `Join` could leave it waiting forever
for another child. For `par let x = f()`, publish the whole result as
a value without signalling failure.

For a [captured parallel binding](parallel.md#capturing-a-pending-result),
give the parent and its local closures one logical result slot. Emit
`Join` only on paths where the slot is still pending at a read or a
required escape or handoff. On success install the resolved value once.
Route interruption through ordinary cleanup before publishing any
closure. Resolve a returned closure before cancelling unused children.
Only resolved captures can leave the scope or cross tasks. Apply normal
isolation checks to the resolved values. Never send the parent's slot.
Eliminate redundant checks where a successful join dominates the use.

## Lowering a scope exit

A return first moves the pending value into a protected slot. If the
parent propagates an error, record its signal in the
[same first-error slot](parallel.md#scope-exit-and-failure) used by
children, preserving any earlier winner. Cancel unfinished children, call
`rt_scope_drain`, and resolve the outcome. The drain may park with the
parent's cancellation masked. Drop a superseded return value. Run armed
exit actions and release initialized locals in reverse ownership order.
A returned [connection](sync.md#checking-out-a-connection) keeps its ARC
claim in the protected result slot. No pool-specific release is inserted.
Continue through outer cleanup blocks until reaching a handler or function
exit. The cancellation edge bypasses ordinary error handlers.

A function returning a plain value can still have a cancellation edge.
A trap has no cleanup guarantee. Never model a
Finch failure by unwinding Rust through native Finch frames.

## Scoped operations

For an [indirect call](scoped.md#passing-scoped-as-a-function), keep
the cleanup paths on the standard declaration's callable entry or
specialize a known call to the direct form. Check the exit callback
before erasing target information. An ordinary target on another
dispatch path keeps its own body. Inlining must preserve these rules.

For [`scoped`](scoped.md), track an armed `onExit` action separately
from ARC claims. Prepare the closure environments before acquisition.
With no `acquire:` arm on entry. Otherwise arm on normal handoff, before
the first cancellation check after return. Treat [`.err` and `nil`](scoped.md#fallible-acquisition)
as ordinary returns, even if the native calling convention uses a
separate error status. Keep the original acquisition value alive for
`onExit` when `?` propagates an error from the body. The body's result
has its own slot.

```text
acquire cancelled before handoff -> drop prepared captures, propagate
handoff(value) -> keep value live, arm action, check cancellation
ready          -> call body
returned       -> save body value, including any error, drain
cancelled      -> save cancellation, drain
drained        -> consume armed action, call onExit with masking
finished       -> release inputs and captures, resume saved outcome
```

For a [direct grant](scoped.md#cancelled-after-a-grant-but-before-resuming),
the runtime wait record owns the obligation until the acquiring task
adopts it. A direct return to `scoped` transfers the obligation to its
armed action before a cancellation branch can bypass it. **Reject**
MIR that clears the record, polls for cancellation and only then arms
cleanup. If an acquiring helper does more work before returning, it
must protect its own partial acquisition across any intervening poll.

The cancellation check at handoff can lead straight to the cancelled
path. No child may still use the resource when the action runs. Apply
the [exit action checks](scoped.md#checking-exit-actions) to the action
and its implicit releases. Keep the potentially parking child drain
outside the action. Ensure all inputs survive isolation and last-use
analysis. Reject an exit with an armed action
or a second invocation on the same path. Nested operations consume
their actions inside out. Copies of a mutex handle never duplicate or
postpone the unlock. An ordinary labeled closure has no such lowering.

## Verifier and optimizer boundaries

Reject a read from an uninitialized slot, an invalid projected tag, a
missing successor, a return with outstanding children, a drop of a moved
claim, or a live owned slot lost at an exit. Treat `StorageDead` as a
lifetime assertion. It never releases a claim by itself.

Borrow inference, retain/release pairing, loop hoisting, and last-use
moves are optional later passes. Do not reorder a release across a
uniqueness observation, a publication barrier, a possible last release,
or cleanup using the value. Differential tests should compare outcomes,
destruction traces where observable, and outstanding claims with and
without each pass.
