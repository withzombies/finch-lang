# Workers, stacks, and sysmon

*Runtime proposals from exchanges 7–13, 21, 30, 44–45, 59, and 62–64.*
The [one-worker test](scheduler.md) establishes that a task can park.
This chapter asks how to keep a service responsive when a worker stops
making progress.

## Separate task, worker, and execution capacity

A task owns its suspended computation. A worker is an OS thread with a
scheduler stack. A permit is the right to execute a runnable Finch task.
An initial configuration might use one permit per CPU. The count of OS
threads can exceed the number of permits when blocking calls are active.

```text
Task    { stack_lo, stack_hi, guard, saved_context, state, scope,
          cancellation, wait_generation, locks_held, suspects }
Worker  { scheduler_context, current_task, permit, state, generation,
          foreign_entry_time, local_queue }
Runtime { permits, global_ready, sleepers, timers, poller, blocking_pool }
```

Build synchronized local queues and a global injection queue in the
first M:N milestone. Run local work, periodically check global
work and expired timers, steal a bounded batch of eligible tasks, and
finally park on the poller. Ensure a new enqueue can wake an idle worker.
Keep pinned tasks in a separate lane. Stealing a suspended task requires
proof that its entire live stack can migrate.

Start with locked queues and explicit overflow to the global queue.
Measure tail latency under a pair of tasks repeatedly waking each other
while unrelated requests arrive. Only try a Chase–Lev deque if queue
contention justifies the extra synchronization and storage lifetime work.

## What can move if C never returns?

Keep a stealable lane for never-started tasks and tasks proven safe to
migrate. A thief takes entries under the queue lock. Claim each runnable
task exactly once, including when the owner is returning concurrently.
Workers must release queue locks before calling native code. The monitor
must be able to signal a thief without cooperation from the blocked worker.

A queue containing pinned continuations is harder. Before migration is
safe, prohibit potentially unbounded direct calls on a worker needed by
other pinned tasks. Offload them to the blocking pool. For an unexpectedly
stuck direct call, only eligible work can be rescued. Keep poller dispatch
and timer wakeups independent of that worker. Track stranded pinned tasks
explicitly. A spare worker cannot resume a thread-affine continuation.

Bound replacement workers and pool capacity. Under saturation apply backpressure
or reject new blocking jobs. A forever-blocked operation retains its stack,
arguments, and resources. Its enclosing scope may never finish. For a hard
deadline on an uncooperative dependency, process isolation is a separate
option to evaluate. Queue stealing gives unrelated tasks a chance to run.

## Entering and leaving a stack

A task starts on an aligned stack with a trampoline as its first entry.
The trampoline receives a task box, invokes the generated thunk, and
transfers control back to the scheduler for terminal publication and
reclamation. A cooperative switch happens at a call boundary. Preserve
the target's required stack pointer, return continuation, callee-saved
registers, floating-point state, and platform-specific state.

The original x86-64 System V sketch saved `rsp`, `rbp`, `rbx`, and
`r12–r15`, returning via the saved stack. The AArch64 sketch included
`sp`, `x19–x30`, and `d8–d15`. These are starting points for ABI review.
Test alignment, stack probes, unwinding metadata, platform register
restrictions, and register preservation across optimized builds. Never
keep an exclusive Rust borrow of worker state live while another task
can access it. No scheduler lock may survive a context switch.

## The stack-growth experiment

Start with fixed guarded stacks. Compare a 64 KiB trial size and larger
virtual reservations against the proposed 2 KiB initial copying stack.
Measure committed memory separately from virtual size. A candidate
check for a downward-growing stack works as follows.

```text
required = checked_sum(frame, outgoing_args, saved_state, safety_margin)
if available_below_sp < required: enter slow path on scheduler stack
if preempt_requested: poll for yield and cancellation
```

The original guard zone was 512 B to 1 KiB. A candidate task pointer
register was `r14` or `x28`. Verify backend support before reserving one.
Leaf elision requires a proven bound on total unchecked stack use,
including spills and ABI work. A guard page alone is insufficient if a
large frame skips it. Test deep recursion and a single large frame.

For movable stacks, save live arguments before entering `rt_morestack`.
On the worker stack grow until the new space covers the current frame
request, copy the active suffix, repair every relocatable reference,
restore state, then retry the prologue. Saved frame pointers, stack
arguments, compiler temporaries, foreign pointers, and unwind records
all need an accounting. An untracked address invalidates the experiment.
Keep fixed stacks if the backend cannot provide the required evidence.

## Two jobs for a monitor

The conversation used `sysmon` for both fairness and blocking-call
recovery. Test blocking recovery in the first M:N milestone. Compare
monitoring and retaking work in [Go's runtime source](https://go.dev/src/runtime/proc.go).

**Fairness.** Track a progress epoch, last dispatch time, and running
task generation. If a task exceeds its time budget, set a synchronized
request for that generation. Poll at call boundaries and loop back edges.
A stale request must not cancel a new task. An ordinary yield gives other
work a chance to run. Cancellation instead follows cleanup edges. The
suggested 10 ms interval is a benchmark input, not a scheduling guarantee.

The earlier sentinel proposal replaced the guard with the maximum address.
Keep preemption and capacity separate initially. A preemption request must
never hide genuine exhaustion. Deferring a yield while a hot lock is held
may help a short critical section. An unbounded exemption can starve
every waiter, so measure it separately and retain loop polls. Signal-based
asynchronous preemption would require a distinct safe-point design.

**Blocking recovery.** A blocking syscall on the worker consumes its OS
thread. Known blocking calls initially use a bounded pool.
For an unexpectedly long direct call, use the following proposed
supervised handoff. Publish the worker's state before it enters native
code. Synchronize all transitions with the worker lock and generation.

| Event | State and action |
| --- | --- |
| Direct entry | Running → InForeign(g). Pin the caller. Record start time and permit. |
| Quick return | InForeign(g) → Running. Keep the same permit. |
| Monitor wins | InForeign(g) → HandedOff(g). Transfer the permit once, expose eligible queued work, and wake a spare worker. |
| Late return | HandedOff(g) → WaitingForPermit. Reacquire capacity before resuming Finch. |
| Old monitor tick | Ignore a mismatched generation or an already returned call. |

Never steal a live native stack or resume the caller on another worker
while C is using it. A returning pinned worker needs a fair way to
reacquire a permit. Limit replacement threads. Repeatedly compensating
for CPU-heavy foreign calls can oversubscribe the machine. Expose time
in foreign code, handoff counts, permit wait, queue length, and pinned
work in a task dump. Include [mutex ownership and wait sites](sync.md#debugging-a-stalled-task)
so a blocked owner remains visible after its worker hands off capacity.

**Tests.** Force a foreign return on either side of the monitor decision,
then immediately enter a new call on the same worker. Check that total
permits are conserved, no task runs twice, and an unrelated timer can
fire during the blocked call. Repeat with the spare-worker limit reached
and with cancellation requested while the caller is pinned.
