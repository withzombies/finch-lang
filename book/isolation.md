# Sharing and transfer

ARC answers when storage can be reclaimed. Isolation answers who may
access mutable state. An object can be alive and still be unsafe to share.

## Two ways across a task boundary

| Contract | Permission after crossing |
| --- | --- |
| `Send` | Both tasks can keep using their own bindings safely. |
| `sending T` for a non-shareable value | The receiving side gains exclusive access. All sending-side aliases become unusable. |
| Ordinary non-shareable parameter | The callee can use and mutate the object in this task. It cannot transfer it away. |

See [inferred sharing and cycle facts](markers.md) for derivation rules.
Finch uses `Send` to mean **safe to share**. The compiler derives it for
scalars, strings, and value aggregates whose contents are all shareable.
Every class is task-local, even one with only immutable fields.
A [`Socket`](resources.md#sharing-a-socket) is a trusted shared handle.
Two tasks may use copies of the handle without transferring ownership.
Wrapping it in a class still leaves that class task-local.
The initial safe subset excludes module-level `var`, manual
assertions of `Send`, and capturing mutable local slots by reference across
tasks. [Module bindings](state.md) permit only constants, atomics and
service handles. See [closures](closures.md) for same-task mutation.

Start `par let` with only shareable arguments, captures, results, and errors.
Capture a mutable value binding by taking a snapshot at the call site.
Later permit exclusive transfer with a checked `sending` signature in either
direction. A transferring result must be disconnected from everything the
callee leaves accessible. Do not let a task-local alias escape via a closure,
an erased trait value, or a foreign handle.

## An alias hidden in an enum

This compiler fixture uses a standard library internal channel.
Applications use [higher-level operations](flows.md) that own the queue
and its lifetime.

```finch
class Buffer {
    var bytes: [Int]
}

enum Job {
    case pending(Buffer)
    case finished(Int)
}

func submit(queue: Channel<sending Job>) -> Result<Void, SendError> {
    let buffer = Buffer(bytes: [1])
    let job = Job.pending(buffer)
    let result = queue.send(job)
    // Reject the following use
    print(buffer.bytes.count)
    return result
}
```

The channel consumes the job, including the region reachable through
`.pending`. Removing that read makes the example valid. The diagnostic
should name the alias, the construction of `job`, and the send. Replacing
`buffer` with an ordinary parameter also fails, this time at the send,
because the caller could still hold an alias.

Under the proposed failure rule, once argument ownership passes
to the operation, the caller loses access on every outgoing edge. A failed
send destroys the undelivered value. A committed send leaves it owned by
the queue or receiver. If callers need the value back, design a separate
operation returning an explicit rejected payload. Cancellation cannot give
both parties the value.

## A conservative checker

Use per-function dataflow over the typed control-flow graph, inspired by
[region-based isolation](https://github.com/swiftlang/swift-evolution/blob/main/proposals/0414-region-based-isolation.md)
and [sending parameters and results](https://github.com/swiftlang/swift-evolution/blob/main/proposals/0430-transferring-parameters-and-results.md).
A region groups references that might reach common mutable storage. The
analysis can reject a safe program when it lacks enough information.

1. Fresh allocations and checked transferring inputs start disconnected.
   Ordinary non-shareable inputs start attached to the caller.
2. Merge regions on aliasing, field stores, aggregate construction, and
   capture. A caller attachment survives merges. Conservatively connect
   ordinary non-shareable arguments and results of opaque calls. Treat an
   unknown origin as attached. Include the receiver and closure environment.
3. To transfer, require a disconnected region. Reject overlapping arguments
   that would both consume it or leave simultaneous access. Mark every
   alias unavailable. Include aliases still needed by a scoped cleanup.
4. At a control-flow join take the transitive closure of possible aliases
   from either predecessor. A value must be available on **all** incoming
   paths to be read. Iterate loop back edges to a fixed point. Track fresh
   assignments separately so rebinding a slot cannot revive a stale alias.

**Reject** a read after a conditional send even if one branch never sent.
Also reject a loop that sends the same object twice. A union-find table can
represent a partition within a block. A single walk in source order misses
both the control-flow problem and the cleanup edges.

An accepted transfer still needs [ownership elaboration](handoff.md).
The sender must retire redundant owned bindings before publication.
Otherwise compiler-generated cleanup could touch a transferred object
even when the user never mentions it again.

## Shared state

Start with a trusted `Mutex<T>` restricted to shareable value payloads.
[`read`, `update` and `withLock`](sync.md#the-mutex-owns-its-data)
serialize access through a [scoped operation](resources.md).
A value snapshot may leave the critical section. No reference to the
protected slot may escape. Keep the wait cancellable. Serialize
cancellation with the [ownership handoff](sync.md#task-owned-mutual-exclusion).
Once acquired, install unlock before checking cancellation again.

[Suspension under a lock](sync.md#suspension-while-holding-a-mutex)
is legal. A task retains ownership while it waits, even through helper
calls. Prefer short critical sections to limit contention.
[`sync.withLocks`](sync.md#locking-several-mutexes) protects 2–10
values through a single update. Its ordering cannot prevent cycles
involving other held locks. Use [task dumps](sync.md#debugging-a-stalled-task)
to trace a wait back to the owner.
