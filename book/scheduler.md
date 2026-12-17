# Scheduling and I/O

The smallest convincing demo uses **one OS worker**. Task A enters several
ordinary Finch functions and waits on a socket. B runs on the same worker,
writes to the other end, and finishes. A resumes inside the original call
and returns through the same frames. Repeat immediately on two workers
with a backlog larger than the worker count in the same milestone.

## What owns the stack?

A task owns its stack, saved context, cancellation state, and references to
its scope and current wait. A worker owns a scheduler stack and the right
to execute at most one task at a time. Only the executing worker may save
that task's context. Reclaim a completed stack from the scheduler after the
switch back. Never unwind Rust frames across a context switch.

Start with a maintained stack-switch implementation if it satisfies the
target ABI, stack protection, and tooling requirements. Use fixed guarded
stacks and fail safely on exhaustion. Verify probing for frames large
enough to skip a guard page. Keep tasks pinned to their original workers
until migration has been checked for foreign thread-local state, register
preservation, and synchronization. Multiple workers can share incoming
jobs before suspended stacks migrate.

## The dangerous interval before sleep

A socket read would block. Readiness might arrive before the worker saves
the current task's registers. Immediately enqueuing the task would allow
another worker to resume a stack still in use. Simply ignoring the event
could lose the only wakeup.

Start with a lock protecting each wait registration and its transitions.
Use a unique generation for each wait. Hold a live reference to the task
until the registration and any queued wake have been retired.

| State | Event | Action under synchronization |
| --- | --- | --- |
| Running | Prepare to wait | Publish a fresh registration in Parking. |
| Parking | Wake or cancel | Record a pending wake. The task stays off the queue. |
| Parking | Retry succeeds before switching | Retire the registration and continue running. |
| Parking | Scheduler now owns saved context | If a wake is pending, make runnable and enqueue once. Otherwise enter Parked. |
| Parked | Wake or cancel | Make runnable and enqueue once. |
| Runnable | Worker claims task | Remove from queue and give one worker exclusive execution. |
| Any | Event for an old generation | Ignore the stale event. |

Publish readiness interest, then recheck cancellation and retry the
nonblocking operation **before** sleeping. Cancellation is sticky even if
readiness wins the wake. On resume retire the waiter, observe cancellation,
and retry as needed. A successful operation may already have consumed
bytes. Never repeat a completed side effect just because cancellation
arrived. Serialize close with deregistration and keep event tokens valid
until outstanding deliveries are harmless.

A [committed grant](scoped.md#cancelled-after-a-grant-but-before-resuming)
carries ownership. Keep its outcome separate from the wake event.
If cancellation and a grant both arrive before dispatch, enqueue the
task once and preserve both facts. Before retiring the registration,
transfer the grant to a protected owner. A pending cancellation must
pass through that owner's cleanup. The scheduler never retries a
committed acquisition or invokes application cleanup on the waking
worker.

Use level-triggered readiness first with one waiter per direction per socket.
Test kqueue on macOS and epoll on Linux. Route timers, joins, and channel
waits through the same parking rules. Wake an idle poller when new work
arrives. Keep blocking file operations, DNS, and foreign calls off the
worker via a bounded pool.

## How to falsify the design

Drive the transitions with a deterministic fake poller. Inject readiness,
cancellation, timeout, and close before registration, after registration,
during the switch, and after parking. Deliver duplicate events and reuse
a descriptor number. Assert at most one active worker per task, no lost
completion, no access after retirement, and one cleanup per registration.
Repeat with real sockets under contention.

Use locked queues and steal eligible work from the outset. Poll for
cancellation and yield at loop back edges. Measure queue contention,
idle wake latency, stack memory per parked task, and arrival fairness
before considering lock-free queues.

## From a readiness event to a task

The poll descriptor holds separate read and write wait slots, an open
generation, and a closing flag. A kernel event identifies a stable token.
Look up the registration and compare its generation before following a
task reference. Closing retires both slots and wakes waiters with a
terminal reason. A stale event from an old descriptor number must not
wake the next connection using that number.

The edge-triggered variant in exchange 64 uses epoll or kqueue readiness
notifications. Before adopting it, handle readiness arriving between
the first failed operation and registration. Retry after publishing the
slot and keep a readiness indication until the operation would block
again. Treat end-of-stream and error as reasons to retry or terminate.
Readiness alone never promises that the next read has data.

A later Linux `io_uring` experiment would complete submitted operations
rather than simply wake a waiter to retry. Keep buffers and registrations
alive through the definitive completion, even after requesting cancellation.
Compare against the readiness path plus blocking pool on the same workload
before maintaining a second I/O backend.

Use the same registration lifetime rules for [locks](sync.md) and
[child joins](tasks.md). For queue fairness, stack bounds, and the
monitor see [workers and sysmon](workers.md).
