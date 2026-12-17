# Finding and collecting local cycles

*Design proposal from exchanges 36–39, 47, 49, and 55–56.* Use the
[Bacon–Rajan trial deletion idea](https://doi.org/10.1007/3-540-45337-7_12)
within one task's isolated graph. This variant keeps scratch counts and
pauses the owning task during a sweep. It makes no claim about a bound
on pause duration or about collecting cycles spanning tasks.

## Two facts for the compiler

Build a graph of strong storage edges after resolving concrete layouts.
Include class fields, boxed payloads, closure environments, CoW storage,
and possible enum payloads. Expand inline values to describe their heap
edges. Exclude weak links. Track mutation and construction rules as facts
on edges. Compute strongly connected components (SCCs).

- `can_cycle` means an allocation could be a member of a cycle. Consider
  nontrivial SCCs and singleton self-loops. Only exclude immutable cycles
  if construction cannot tie a knot through initialization, captured
  state, unsafe code, or a foreign handle.
- `reaches_cycle` means that the value itself or something it owns could
  participate. Propagate that bit backwards through the graph. Check
  [incoming ownership](handoff.md#when-a-cycle-owns-the-buffer) separately
  before skipping a transfer drain.

| Value | Can be a member | May reach a cycle |
| --- | --- | --- |
| String buffer | No | No |
| Mutable buffer containing only bytes | No | No |
| Node with a mutable optional next link | Yes | Yes |
| Box owning a Node with no edge back to the box | No | Yes |
| Array buffer in a Node → array → Node graph | Yes | Yes |
| Unknown erased payload | Assume yes when boxed | Yes |

Select `rt_rc_dec_cyclic` for a potential member. Only this path needs
candidate buffering on its own non-final release. Releasing an acyclic
box still releases the contained Node using
the Node's own policy. The box needs a pre-send check even if its own
release uses `rt_rc_dec_acyclic`.

Specialize facts for `Box<Int>` and `Box<Node>`. Treat unknown closures
and open existentials conservatively. A sealed trait can take the union
of known implementations. Keep acyclicity
internal. Record the inferred proof of **no reachable cycle** in compiler
metadata and invalidate dependent code generation if it changes.

## Candidate lifecycle

A task owns a list of possible roots called `suspects`. The list follows
the task across worker migration. It must never keep an object alive by
adding to its strong count. A candidate needs an unlinkable entry or a
stable slot with a generation. Start with a doubly linked intrusive list.
Before freeing an object, unlink it in constant time. A dead pointer cannot
be made safe by checking its color after deallocation.

```text
release_local(x):
    decrement checked count
    if count == 0:
        unlink x if buffered
        enqueue ordinary destruction of x
    else if descriptor(x).can_cycle and not buffered(x):
        color x purple
        link x into current_task.suspects
```

Process destruction with an explicit worklist to bound stack depth. A
retain of a purple object may leave it buffered for re-evaluation. Never
put a shared object in a local list. A threshold (try 128 entries) requests
a sweep at a safe point. An idle wait is another opportunity. A boundary
[transfer drain](handoff.md) and final task teardown are mandatory when
local collector references could survive the handoff.

## One sweep, including outgoing edges

1. **Gray.** Detach the candidate batch under exclusive task access.
   Traverse local strong edges, stopping before [resources with
   `Drop`](#an-acyclic-resource-owned-by-a-cycle). Record each
   object's strong count in scratch space once. For each internal owning
   edge subtract one from the target's scratch count. Two fields pointing
   at the same object count twice. Skip shared targets and weak edges.
2. **Black.** Every positive residual count is an external root. Mark
   these and everything locally reachable from them live. Real counts
   never changed, so restoration only discards scratch state.
3. **White.** The remaining nodes form the garbage set. Mark the entire
   set before destroying any member. Unlink collector entries and clear
   [weak targets](weak.md) before freeing any member.
4. Release every edge **leaving** the garbage set exactly once, including
   edges to shared objects. Queue claims on `Drop` instances for release
   after the sweep. Skip edges entirely inside the set. Destroy
   non-reference payload resources and free each white allocation once.
   A generic destructor that decrements all children would double-count
   internal edges here. Retire scratch references before freeing storage.
5. Restore live nodes to black and unbuffered. Route new candidates from
   outgoing releases to the next batch. At mandatory drains repeat until
   the worklist and candidate list are empty. Never requeue a surviving
   candidate solely because it survived.

Use no user callbacks, reentrant collection, suspension, or cancellation
delivery during the sweep. Forbid resurrection. A collector that cannot
obtain scratch memory must stop before publication or use a defined fatal
allocation path. Partial collection must never authorize a send.

## An acyclic resource owned by a cycle

**Collector experiment for [`Drop`](resources.md#user-defined-cleanup).**
Suppose `A` owns `B`, `B` owns `A`, and `B` also owns a subscription.
The subscription owns only a slot with a Boolean flag. The publisher
holds a second reference to the slot.

```text
A ⇄ B → Subscription → Slot ← Publisher
```

Ordinary gray traversal could put the subscription in the garbage set
alongside the ring. Freeing it there would either skip its hook or run
user code inside the sweep. For this experiment, stop traversal at
hook-bearing instances proven to have no reachable strong cycle. Their
strong descendants cannot lead back into the ring.

Treat each edge from a dead holder to such an instance as an outgoing
claim. Move the claim to the owning task's pending release list without
decrementing it. Retire scratch references and restore collector state
before processing these releases. Finish that work before returning
to user code. At a mandatory drain, include pending releases and any
new candidates before [publishing a transfer](handoff.md#lowering-order).

With no surviving handle, the hook disables the slot exactly once
after the sweep. With a second live handle the slot stays active.
Repeat with two edges from the ring to the same subscription. Retire
both claims and count just one final hook. No callback runs while
the collector is deciding which objects are live.

## Trace a ring

```text
root ──► A ──► B ──► shared string S
         ▲     │
         └─────┘
```

Initially A has two claims and B one. Dropping root leaves A purple at
one. Trial removal of the two internal edges leaves residuals (0, 0).
Free A and B together and release S once. If another local owns B, the
residuals are (0, 1). Blackening B reaches A and preserves both. If root
is the live send argument instead, the residual on A keeps the entire
ring alive until ownership transfers.

A graph can have a single buffered root and millions of descendants. A
bounded number of candidates only bounds the queue length. Measure nodes
and edges visited, scratch size, and time spent in mandatory drains.

## What the collector cannot see

Omit weak handles in the first collector experiment. A cycle through a
shared mutex, mailbox, or foreign registry requires explicit disconnection
or a separate collection algorithm. Prefer a scoped task and an explicit
close path for resources. [Weak properties](weak.md) can break known
back edges. They still need isolation checks because a
live weak target can be recovered as a strong reference.

**Regression cases.** Test a self-loop, duplicate edges, two roots into
one ring, a dead ring pointing into a live one, a candidate freed before
the threshold, a boxed existential with a back edge, cancellation during
handoff, and a root released by the last scoped cleanup on task exit.
Check list membership as well as allocation counts.
