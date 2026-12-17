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

## Interrupting a wait

Check external cancellation, [local timeout expiry](patterns-reliability.md#cancellation-and-cleanup)
and [failure in an enclosing scope](parallel.md#what-if-the-parent-is-waiting-elsewhere). A wake
can be coalesced with readiness or arrive before a waiter exists.
Record the cause independently. Recheck it after publishing the
registration and on resumption, before retrying or sleeping again.
An idle socket must never need a second event to release the parent.

For a scope failure, preserve the identity of the failing scope through
cleanup. A [committed grant](scoped.md#cancelled-after-a-grant-but-before-resuming)
still passes to its protected owner first. Masked cleanup may wait for
children to drain. Leave the cause pending without repeatedly waking
that wait. Resume delivery when the mask ends.

## Sharing a poll registration

Use level-triggered readiness first. A [shared socket](resources.md#sharing-a-socket)
has one active poll waiter per direction. Queue additional operations
on that direction with cancellable task waits. Allow the other direction
to progress independently. Never hold an internal lock across a park.
On completion or cancellation pass the turn to the next live waiter.
Serialize cancellation, progress and close so a retry cannot repeat a
completed operation. Close stops new admissions and wakes both active
and queued waiters. Keep the descriptor alive through any in-flight
native access and check the generation before retrying.

Test kqueue on macOS and epoll on Linux. Route timers, joins, and channel
waits through the same parking rules. Wake an idle poller when new work
arrives. Keep blocking file operations, DNS, and foreign calls off the
worker via a bounded pool. On **macOS arm64**, the `kqueue` poller,
AArch64 fixed-stack green threads, work-stealing workers, and blocking
FFI pool are implemented and tested; the Linux `epoll` backend and
movable stacks remain open.

## The SchedulerHooks bridge

To keep synchronization primitives (`Scope`, `Mutex`, `Semaphore`,
`Service`, and `withTimeout`) testable in isolation without tying their
internals directly to the M:N worker loop, `finch-rt` decouples them
through a `SchedulerHooks` trait (`finch-rt/src/sync/bridge.rs` and
`finch-rt/src/sched_bridge.rs`).

When a `Runtime` boots on **macOS arm64**, it installs
`GreenThreadSchedulerHooks`, which multiplexes two execution contexts
using high-bit namespace tags:

- **Green-thread tasks (`GREEN_TASK_ID_BIT = 1 << 63`) and `kqueue` timers
  (`KQUEUE_TIMER_BIT = 1 << 63`).** Inside an active green thread on a
  Finch worker, `spawn_child_task`, `park_waiter`, `wake_waiter`,
  `notify_task_interrupted`, and `schedule_timer` route directly to
  `rt-sched`'s `ParkStateMachine`, AArch64 context switcher
  (`park_current_task`), and `kqueue` reactor — never blocking an OS
  worker thread. Both unconditional ancestor cancellation and targeted
  `ScopeId` interruptions propagate into `Task::park` so parked sockets,
  timers, and synchronization waits wake immediately.
- **OS-thread fallback (bit 63 clear).** When called from an ordinary
  Rust OS thread outside `Runtime` (for example, standalone Rust unit
  tests exercising mutex handoff or scope draining), every hook delegates
  transparently to the default OS-thread + `Condvar` + timer-wheel
  backend.

To prevent lock-order deadlocks, the bridge enforces a strict hierarchy:
look up the task's `GreenTaskSlot` and release the global `green_tasks`
map lock before locking `slot.state`; `slot.state` may call into
`Task::park` (never the reverse); and neither lock is ever held across
`park_current_task` or `RuntimeInner::enqueue_task`.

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
