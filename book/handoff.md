# What the compiler inserts before a send

*Exchanges 17–19, 33, 38–39, 49–50, 54, and 64.* This is the contract
between region analysis, ARC insertion, the local collector, and a channel.
This fixture uses a channel internal to the [standard library](flows.md).
The same preparation applies to a task capture or result. A
`sending` parameter on an ordinary same-task call consumes access but
does not itself publish a value to another worker.

## Keep three operations distinct

| Operation | Reason | Can the task park? |
| --- | --- | --- |
| `FlushSuspects` | Remove local collector references while a live root still protects the graph. | No in the first collector. It can take time. |
| `ChannelSend` | Give a message to a receiver or queue. | Yes, for capacity or rendezvous. |
| `ScopeDrain` | Wait for every child to finish cleanup. | Yes, with cancellation masked. |

An ordinary socket suspension needs no transfer drain. A non-suspending
send to a queue with spare capacity may require one. Tying the drain only
to park points would miss that case.

## A send with a hidden root

```finch
class Node {
    let name: String
    var next: Node?
}

func submit(out: Channel<sending Node>, name: String)
    -> Result<Void, SendError> {
    let a = Node(name: name, next: nil)
    let b = Node(name: name, next: .some(a))
    a.next = .some(b)
    out.send(a)?
    print(name)
    return .ok(())
}
```

The sender retains `name`. It loses `a` and `b`. A hidden detail is that
an unused binding such as `b` can still hold an owned reference whose
cleanup would run in the sender later. The compiler must end that ownership
**before** draining. Merely rejecting future source reads leaves a release
that can race the receiver.

After constructing the ring, each node has two claims. Move `a` into a
private outgoing slot, then end the redundant `b` claim. B goes from two
to one and enters the suspect list. During the drain the outgoing slot
keeps A live. After trial deletion A has one external claim, which keeps
B live too. Both leave the collector black. The shared name must use
atomic counts by publication. For this to work, region
analysis must also exclude a live incoming edge from any local object
outside the transferred graph. Draining removes dead incoming cycles.
It cannot remove an edge from a live owner. A post-send read of
`b.name` would fail even though reading the independent `name` is valid.

## Lowering order

For the initial implementation require a whole transferable root with
provably removable external aliases. If a field, unknown closure, scoped
cleanup, or stale weak handle prevents discharging an alias, reject the
transfer until the checker can model it. Never delete an internal edge
simply because its target was in the same alias partition.

```text
bb_prepare:
    msg = Move(a)                         // one private owner
    RcDec(b, cyclic=true)                 // ends the extra local claim
    StorageDead(b)
    FlushSuspects(task)                   // msg remains a live root
    MakeSharedLeaves(msg)                 // name may stay with sender
    ChannelSend(out, Move(msg)) -> ok, error, cancelled

ok:
    Print(name)
    goto finish
error:
    save ordinary error
    goto finish
cancelled:
    save cancellation
    goto finish
finish:
    RcDec(name, cyclic=false)
    release out
    resume saved outcome or return
```

The consuming channel operation takes the message on **every** edge.
No successor releases `msg`. The compiler handles cancellation observed
before the consuming call by dropping the private slot locally. The narrow
interval from the final drain through handing ownership to the runtime
must not execute user code, insert a poll, or decrement an alias that
can repopulate the list. If preparation is interrupted or retried, repeat
the barrier after the last such effect. Keep diagnostics and allocation
failures outside the irreversible commit section.

## When a cycle owns the buffer

Consider the same ring with one extra field. This time send only
the task-local buffer. The arrows represent strong references.

```text
A ⇄ B → Buffer ← outgoing slot
```

The buffer contains only bytes. Its `reaches_cycle` bit is false
in every case below. What changes is who else owns it.

- With no edge from B and no other claims, send the buffer directly.
- If the ring is unreachable and the handoff relies on collecting it,
  keep the outgoing slot rooted and drain the sender's collector.
  The [sweep](cycles.md#one-sweep-including-outgoing-edges) releases
  B's claim exactly once. Finish pending releases before publication.
- **Reject** the transfer if a live owner can still reach the buffer
  through B. Also reject it if the checker cannot prove that all
  outside claims will be retired, including when the required collector
  is disabled. An empty candidate list alone proves no such thing.

## Site selection in MIR

Run this pass after capture expansion, region checks, and ownership
elaboration. Use `reaches_cycle` from [cycle analysis](cycles.md) and
actual publication effects from built-ins or checked wrapper metadata.

```text
for each cross-task publication in control-flow order:
    evaluate and validate all arguments
    materialize owned outgoing slots
    retire redundant external owners of transferred regions
    reject unless every remaining external claim on exclusive state
        is proven to be retired by the mandatory drain
    if any outgoing local graph might reach a cycle
       or an exclusive transfer relies on draining incoming claims:
        emit FlushSuspects(current_task)
    for each outgoing slot:
        if copied across tasks: emit MakeShared(slot)
        if transferred: prepare any aliased shareable descendants
    pass all slots to the consuming runtime operation
```

| Site | Collector work | Count work |
| --- | --- | --- |
| Move a byte buffer with no outside claims | None | Preserve local mode. |
| Move a byte buffer relying on collection of a dead ring | Drain through the last incoming release | Preserve local mode. |
| Move a possibly cyclic `any P` | Guarded drain | Dispatch through witnesses for shared descendants. |
| Copy `[String]` into a child | None | Promote backing graph or reuse shared mode. |
| Publish a child result or error | Use the same rules as an argument. | Prepare before marking completion visible. |
| Store in an already shared container | Drain if converting a local collector participant. | Promote before installation. |
| Exit a task | Drain after the last local cleanup. | Release unused results under their current owner. |

A conservative implementation of `FlushSuspects` tests the task's list
and pending destruction work, then invokes `rt_collect_cycles` until both
are empty. Omit the check only when the outgoing graphs are proven
acyclic and no exclusive transfer relies on that drain. In the
all-atomic implementation count promotion disappears. Local collector
barriers still apply if that collector is enabled.

## Queue commitment and cancellation

A send may wait after the consuming call starts. Let the runtime own a
private message record in state Pending. Keep it rooted and exclusive.
A single synchronized transition decides delivery.

```text
Pending ── enqueue or pair with receiver ──► Committed
Pending ── close, failure, or cancel ──────► Rejected
```

- For buffered channels, installing in the queue transfers ownership.
  For a rendezvous, installing in the receiver's claimed slot does so.
  Use the [park handshake](scheduler.md) if either side must sleep.
- On rejection the sender-side operation adopts and drops the value
  exactly once before propagating an error or cancellation. A foreign
  cancelling worker may request rejection but cannot run the owning
  task's local destructor concurrently.
- After commitment, cancellation cannot retract the message. If a receiver
  is cancelled after accepting, its cleanup owns the drop. If a queue
  discards undelivered values, a designated task adopts them one at a
  time and drains any resulting local candidates.
- A pending record contains no link into the sender's stack or collector.
  No other operation may inspect its local payload while pending. If the
  implementation waits for capacity *before* taking ownership, move the
  final drain after that wait and revalidate the send.

**Verifier test.** On every path into publication, check each outgoing
slot is initialized, transferred aliases have no future drop, and no
candidate-producing effect intervenes after a required drain. Remove
one drain, insert a late release, and duplicate an error-path drop in
three negative IR fixtures. Each must fail before Cranelift runs.
