# RFC — Letting a waiting task resume on another worker

**Status** — Paused on 23 December 2026. Ryan has put the subject aside, so nobody works on it, and
nothing else waits for it. In Finch a started task stays on one OS worker until it ends. Stages 0 to
3 and a test mode that moves every task exist on unfinished branches, saved under
`refs/saved/2026-12-23/`. They are not on `main`. The [questions](#unresolved-questions) stay
unanswered until the work goes on. *Today* describes the runtime at `61999cc0` (December
2026). *Prototype* describes a throwaway build that was measured and deleted.

## Summary

When a task waits and becomes ready again, let an idle worker resume it.
The task's last worker still gets it first in the common case.

- Finch source does not change. There is no new keyword or annotation.
- A task moves only while it is parked and ready. It never moves while it
  runs. Moving at a preemption point is left for a later stage.
- A task that holds something tied to one OS thread stays where it is, for
  as long as it holds it. The runtime counts these holds.
- The feature lands in stages behind a switch, and is off until the
  [gates](#11-the-switch-and-the-default) pass.

**Recommendation: do it, in stages, for waits only.** The gain is large when
work arrives unevenly. The known hazards are few and each has a fix.
Contended locks can get slower, and that must be settled before the feature
is on by default.

## Motivation

A worker that starts many tasks keeps them all. If they wake together, they
queue behind each other while other cores sit idle.

```finch
import tasks

func work(_ units: Int) -> Int {
    var x = 1
    for i in 0..<units * 1000 { x = (x &* 1103515245 &+ i) & 1073741823 }
    return x
}

func main() {
    let answers = (0..<200).stream().parMapOrdered(limit: 200) { i -> Int in
        tasks.sleep(milliseconds: 20)
        return work(20)
    }.toArray()
    precondition(answers.count == 200)
}
```

One worker often starts most of the 200 tasks before the others wake up. After
the sleep, it does nearly all the computing.

A busy neighbor is worse. A task that computes without waiting shares its
worker with tasks that only need a few microseconds. They wait up to 10 ms
for each turn, even when nine other workers have nothing to do. Nobody
knows at launch which task will be busy later.

### What staying costs

The prototype ran the same programs with moves off and on. The host was a
10-core Apple M4 running macOS. **It was shared and busy during every run**,
with a load between 15 and 45. Runs were interleaved and each cell is a median
of five. Read large ratios as real and small ones as noise. Every cell shows
staying, then the prototype. The base was `8121f78d`, before the mutexes, the
waking of workers and the deadlines were rewritten.

| Case | 1 worker | 2 workers | 4 workers | 10 workers |
| --- | --- | --- | --- | --- |
| Burst: 1,000 tasks wait, then compute, wall ms | 870 → 879 | 792 → 420 | 828 → 311 | 798 → 317 |
| Burst, cores busy | 0.86 → 0.87 | 0.94 → 1.79 | 0.91 → 2.42 | 0.94 → 2.47 |
| Uneven I/O: 64 tasks, 100 waits each, wall s | 6.79 → 6.74 | 7.62 → 3.93 | 6.97 → 2.50 | 6.03 → 1.95 |
| Uneven I/O, median lateness ms | 64 → 64 | 74 → 30 | 67 → 18 | 58 → 7.4 |
| 100 light tasks and 1 busy task, wall s | 2.34 → 2.35 | 2.39 → 0.27 | 2.38 → 0.27 | 2.38 → 0.35 |
| The same, p99 lateness ms | 12.5 → 14.0 | 13.0 → 3.2 | 14.4 → 4.5 | 13.4 → 9.9 |
| Server, 100 long connections, wall s | 16.8 → 17.7 | 8.7 → 7.0 | 5.5 → 3.7 | 18.5 → 6.2 |
| Server, p50 reply ms | 163 → 169 | 78 → 65 | 41 → 28 | 176 → 38 |
| Server, p99 reply ms | 207 → 220 | 100 → 103 | 73 → 58 | 231 → 201 |
| 100 tasks share one mutex, wall ms | 51 → 55 | 48 → 377 | 48 → 359 | 58 → 490 |

1. **Staying, more workers often add nothing.** In the burst and uneven cases,
   ten workers kept about one core busy.
2. **The results vary a lot when tasks stay.** The outcome depends on which worker
   started what. The mutex case at ten workers took from 54 ms to 10.9 s.
3. **The mutex case got seven to eight times slower.** A
   [later change to mutexes](#the-contended-lock) removed most of that.

A plain `scope.spawn` loop spreads its tasks better at launch. There the gain
was only about 13% to 19% less time with ten workers.

## Guide-level explanation

If accepted, the guide would say this.

> A task runs on one worker at a time. After a wait it may continue on
> another worker. Values, references, locks, deadlines and task-local values
> go with it. You do not need to do anything.
>
> A task stays on its worker while it holds a Rust value that belongs to one
> OS thread. It can move again once the value is released.

Only Rust code can see a move, through `std::thread::current().id()`.

### The rule for Rust bindings

| What the binding does | Can the task move? | What the author does |
| --- | --- | --- |
| A synchronous call | Not during the call | Nothing |
| Returns a handle that is `Send` | Yes | Nothing |
| Returns a handle that is not `Send` | Not until the handle is released | Nothing |
| Runs an `async fn` | Not during the call | Nothing |
| Takes a lock owned by the thread and returns while holding it | It would be unsafe | Return a guard that is not `Send` |
| Keeps state in a thread-local between two calls | It would be wrong | Return a handle that is not `Send` |

The first four rows need no action because `finch-bindgen` already knows
which types are `Send`. The last two are new duties. Today such a library
works by luck, because the task stays. The compiler cannot see hidden
thread-local state, so the guide must state the rule plainly. OpenGL
contexts, some GUI toolkits and `errno`-style "last error" calls are the
usual examples.

`async fn` keeps the promise in [the futures chapter](../../../guide/src/rust-futures.md)
that a future stays on its original worker and may hold an `Rc`.

## Reference-level explanation

### Where a move may happen

Only between two states that exist today in
[`sched/park.rs`](../../../crates/finch-rt/src/sched/park.rs):

```text
Running -> Parking -> Parked -> Runnable -> Running
                                ^^^^^^^^
                                a move happens here
```

A task that yields, or that the monitor interrupts, is also `Runnable`.
It is marked as yielded, and other workers leave it alone in this design.

### Who runs a task that wakes

1. The wake puts the task in the ready lane of its last worker.
2. If that worker is busy and another is idle, one idle worker is woken. As
   for new tasks, at most one woken worker is searching at a time.
3. An idle worker looks in its own lanes, then the global queue, then other
   workers' lanes. It takes the oldest half of a ready lane, at most 16.
4. It skips tasks that must stay and tasks that yielded.

A thief needs an execution permit, as today. The number of running workers
does not grow. The ready lane replaces today's `pinned` lane. It keeps the
fairness turn that started tasks have over new ones.

The lane mutex covers both the push and the steal. No measurement asks for a
lock-free queue, which would be harder to check.

### The contended lock

An unlock used to give the mutex to the oldest waiter, so every turn moved at
the speed of a wake. Since `82fd548c` it leaves the mutex free, and a running
task may take it. A waiter gets it directly once it has waited 1 ms. Fewer
turns now depend on a wake, so moving costs less.

Medians in ms on `61999cc0` with the prototype. Each row names everything
that was switched on.

| Policy | 2 tasks, 4 / 10 workers | 10 tasks, 4 / 10 workers | 100 tasks, 4 / 10 workers | 100 tasks, 10 workers, earlier run |
| --- | --- | --- | --- | --- |
| Stay | 6.8 / 7.0 | 19 / 15 | 47 / 50 | 33 |
| Wake on the last worker, steal at once | 7.0 / 7.2 | 32 / 26 | 100 / 103 | 81 |
| Wake on the waker's worker, steal at once | 12.4 / 5.9 | 20 / 27 | 97 / 76 | not run |
| Wake on the waker's worker, leave a lone task for 100 µs | 8.9 / 6.9 | 17 / 17 | 40 / 34 | 58 |

The main run had nine interleaved rounds at a host load of 41 to 45. The
earlier one had seven at a load near 51. The host has 10 cores.

Two tasks show only noise. With 100 tasks, stealing at once costs 1.5 to 2.5
times as much as staying, where it cost 8 to 12 times before. **No policy
without a time threshold passed the 10% gate.** The policy with one won one
run and lost the other, so it is not proven. A quiet host must repeat all of
them. The threshold with a wake on the last worker took 82 / 87 ms, and 196 ms
in the earlier run. It is dropped.

Forced mode needs none of this. The choice matters only for the default.

### How a task that must stay says so

`Task` gets a count named `stay`. Only the task itself changes it, and only
while it runs. A ready task is not running, so its count cannot change while
a thief reads it under the lane lock.

| Raised when | Lowered when |
| --- | --- |
| A Rust future starts | It completes or is dropped |
| A binding creates a handle that is not `Send` | The handle is released |

A handle that is not `Send` cannot leave its task, so the task that raises
the count also lowers it. A task with a count above zero goes to a separate
lane that only its own worker reads. This is today's behavior, limited to
the tasks that need it.

A screen handle may live as long as the program. Its task then never moves,
and the trace output must show it.

### What stops a task from moving today

**Real constraints.** Each needs work before any task moves.

| Site | Problem | Fix |
| --- | --- | --- |
| [`sched/worker.rs`](../../../crates/finch-rt/src/sched/worker.rs) `switch_to_scheduler`, [`sched/segments.rs`](../../../crates/finch-rt/src/sched/segments.rs) `rt_stack_call`, and callers they are inlined into | The compiler computes a thread-local's address once and reuses it after the switch. On another worker that address is wrong. | Keep each access in a function that is never inlined |
| [`sync/mutex.rs`](../../../crates/finch-rt/src/sync/mutex.rs) `acquire_multi_cores` | The same. `HashSet::new` reads a thread-local, and the function then waits. | Compare the few IDs directly |
| [`arc/cycles/current.rs`](../../../crates/finch-rt/src/arc/cycles/current.rs) `LISTS` | Cycle suspects are kept per thread. After a move, the unlink misses its entry. | Put the list on `Task` |
| [`batteries_sys/dispose.rs`](../../../crates/finch-rt/src/batteries_sys/dispose.rs) `PENDING` | Delayed cleanup is kept per thread | Put it on `Task` |
| [`ffi/future.rs`](../../../crates/finch-rt/src/ffi/future.rs) `drive` | A Rust future may not be `Send` | `stay` |
| [`finch-bindgen/src/summary.rs`](../../../crates/finch-bindgen/src/summary.rs) `Affinity::CreatorThread` | A handle may not be `Send` | `stay` |
| [`sched/asan.rs`](../../../crates/finch-rt/src/sched/asan.rs) `WORKER` | The worker's stack is recorded only when a task first starts there | Record it each time a worker resumes a task |
| [`sched/worker.rs`](../../../crates/finch-rt/src/sched/worker.rs) around `context_switch` | TSan is not told about stack switches | Add its fiber calls |

The first row is real in shipped code, not a theory. On macOS arm64,
`switch_to_scheduler` keeps the address in `x19` across the switch and
`rt_stack_call` keeps one in `x21`. Linux arm64 does the same in `x19` and
`x24`. This is harmless only because tasks stay.

**Habits.** These follow from the current design and can change with it.

- The `pinned` lane, `claim_worker` and the routing in `enqueue_task`.
- The `has_pinned` and `acquire_fair` fairness rules.
- The monitor hands over only new tasks when a worker blocks.
- Each worker expects the root stacks it handed out to come back.
- Four tests that assert staying: `repeated_and_competing_claims_keep_the_first_worker`,
  `global_poll_precedes_both_local_lanes_and_batches_stay_counted`,
  `successive_tasks_reuse_an_empty_root_per_worker_and_keep_their_own_handles`
  and `multi_worker_barrier_and_hundreds_of_tasks_with_single_terminal_outcome`.

**Already safe.** These were read and need no change.

- Saved registers and stack segments. They belong to the task and do not move
  in memory.
- Timers, sockets and files. One reactor thread serves all workers.
- Mutexes, semaphores, actors, services, pools, task-local values and
  cancellation. A mutex records its holder by task ID. So do joins, running
  children and the wait graph, which are split by task and not by thread.
- Deadlines. Each thread adds to its own lane, but the token names the lane,
  so any worker can cancel it.
- Blocks of IDs for each thread. Only uniqueness matters, not their order.
- The regular expressions each thread keeps. A match is one synchronous call.
- Empty stacks kept for each worker. They belong to no task.
- Children that run on their parent's stack. They move with it.
- Synchronous Rust calls and Rust callbacks into Finch. Waiting inside one
  already aborts the program, so such a frame can never be parked.
- `errno`. Every reviewed site reads it before anything can switch.
- Generated code. Cranelift output contains no thread-local access.

## Drawbacks

- A rare scheduling bug could now corrupt memory, where today it could not.
- Rust libraries with hidden per-thread state may break without a message.
- Contended locks may get slower.
- The verification below costs real CI time on every change.

## Rationale and alternatives

**Do nothing.** It leaves cores idle in ordinary programs, against the
[whole-machine rules](../../../AGENTS.md#design-for-the-whole-machine).

**Spread tasks better at launch.** Worth doing anyway, and much cheaper. It
cannot help a busy neighbor or uneven I/O.

**Ask the programmer.** The person who writes the task seldom knows the
answer, and the short program would remain the slow one.

**Move at preemption points too.** A task can be interrupted in any loop, so
far more code must be safe to move. In the first prototype this also made
yielding two to three times slower. Leave it for later.

## Prior art

| System | What it does | What Finch can learn |
| --- | --- | --- |
| [Go](https://go.googlesource.com/go/+/refs/heads/master/src/runtime/proc.go) | Any goroutine may move. It wakes another thread only if a processor is idle and no thread is already searching. | Limit how many workers search at once |
| [`runtime.LockOSThread`](https://pkg.go.dev/runtime#LockOSThread) | A call ties a goroutine to its thread, and no other goroutine runs there | An explicit rule for thread-bound libraries |
| [Tokio](https://docs.rs/tokio/latest/tokio/runtime/index.html) | Steals half a queue. The task woken last sits in a slot that is not stolen. | The slot serves the same purpose as waking onto the waker's worker |
| [Java, JEP 444](https://openjdk.org/jeps/444), read only in excerpts | A virtual thread could not move while in `synchronized` or native code | Pinning surprised users enough to need an event |
| [Java, JEP 491](https://openjdk.org/jeps/491), read only in excerpts | Removed the `synchronized` case. [Native frames still pin](https://docs.oracle.com/en/java/javase/24/core/virtual-threads.html). | Report long stays in the trace |
| [Erlang](https://www.erlang.org/doc/apps/erts/processmanagementoptimizations.md) | Schedulers steal, and also balance load periodically | Stealing alone may be enough at first |
| [.NET](https://devblogs.microsoft.com/dotnet/configureawait-faq/) | A continuation runs on the thread pool unless a context was captured. Code can [declare thread affinity](https://learn.microsoft.com/en-us/dotnet/api/system.threading.thread.beginthreadaffinity). | The stay count is an automatic form of that declaration |
| [Glommio](https://www.datadoghq.com/blog/engineering/introducing-glommio/) | One thread per core, no moves | Good latency, but the application must divide the work |

LLVM has no way to say that a call may change threads. A
[2024 proposal](https://discourse.llvm.org/t/rfc-implement-a-way-to-inform-the-compiler-that-a-function-is-a-fiber-suspend-point/80642)
to add one was shelved. MSVC has the `/GT` option for this purpose. The
[usual advice](https://lists.llvm.org/pipermail/llvm-dev/2016-February/094736.html)
is an access function that is not inlined.

## Verification plan

This is the largest part of the work. A mistake here corrupts memory rarely
and far from its cause. Ordinary tests are not enough, and the prototype
showed that directly: **the runtime's own test suite missed all four faults
injected into it.** Each fault was later caught by a different check.

### What the prototype already showed

| Check | Result |
| --- | --- |
| `finch-rt` tests, moves off | 443 passed. 1 failed: the audit of unsafe code, which rejects the prototype's unmapped additions. |
| `finch-rt` tests, every wake forced to another worker, 4 seeds | 439 passed, 5 failed each time: the audit and the four tests that assert staying |
| 48 programs from `stress/`, forced, 2 seeds, release | All passed with about 146,000 moves |
| The same with `--heavy` added, forced | All passed with about 2.5 million moves, 30 s against 21 s |
| All 50 standard library modules, debug and release, forced, 1 seed | 100 runs passed, 85 s against 74 s |
| ASan, forced | Found a real fault in the ASan support, listed above. After the fix, only the four staying tests and one more failed. That one also fails with moves off. |
| TSan, forced | **Not usable yet.** Five of six unit test runs crashed, hung or stopped early. With moves off, all five runs were clean. |
| Model of the wait and wake protocol | Correct protocol passed. Every broken version failed. |

All of this ran on macOS arm64, except the model, which ran on Linux arm64.
They did not count moves per test, so a passing test may not have moved.

### 1. Forced moves

**What it is.** A runtime mode, `FINCH_TASK_MOVES=force`. Every wake sends
the task to a worker other than its last one. The choice is a hash of the
seed, the task ID and the number of times the task has run. The runtime reads
the setting at startup, so no test needs a change or a rebuild.

A target worker may be blocked, for example by a test barrier. After 5 ms the
last worker may take the task back. The first prototype lacked this rule and
hung. This mode also moves tasks that yielded, which is stricter than the
design.

**How each suite runs.** Set `FINCH_TASK_MOVES=force`,
`FINCH_TASK_MOVES_SEED` and at least four workers, then run the usual command.

| Suite | Command | Profiles |
| --- | --- | --- |
| Workspace | `cargo test --workspace --locked` | debug and `--release` |
| Standard library | `python3 -I scripts/test-stdlib.py`, and `finchc test` for each module | both |
| Stress | the native stress step, plus `--heavy` | both |
| Guide | `finch doctest guide/src --run --extended` | debug |
| Rust interop | `python3 -I scripts/test-rust-guide.py` | both |
| Wisps | build and test `finch-wisps` with this toolchain | both |

**Where.** A new `moves` job in
[toolchain CI](../../../.github/workflows/toolchains.yml), on all three platforms,
with one fixed seed for each pull request. A nightly run uses 20 new seeds
and prints each one.

**Repeating a failure.** The seed repeats the choice of worker. It does not
repeat the timing between threads. A mode with several workers but only one
execution permit would come closer. It was not tried and is not being built.

**Passes when** every suite passes, every run reports more than zero moves,
and at least 95% of eligible wakes change worker.

**Proves** that ordinary Finch code survives a move at each wait it reaches.
**Cannot prove** anything about waits no test reaches, or rare timing.
**Cost.** Up to 1.5 times the normal run in the prototype. Expect one more
CI job per platform of about the current length. Hosted runners were not timed.

### 2. Stale thread-local addresses

**The audit.** Three sources need checking.

- *Runtime source.* List every `thread_local!` and `#[thread_local]`. Record
  for each whether its use can span a wait. A test fails if a new one appears
  without an entry.
- *Generated code.* Cranelift output has none today. A test scans the
  relocations of a compiled program and fails if any thread-local one appears.
- *Rust dependencies and adapters.* They run on the native stack, which cannot
  wait. The existing abort protects them.

**The machine-code check.** Source review cannot show what was inlined, so
`scripts/check-thread-locals.py` inspects the finished
`libfinch_rt.a`. Stage 0 adds it.

1. It starts at `finch_context_switch` and `rt_stack_call` and walks direct
   calls backward to find every function that may switch.
2. It fails if one of them also contains a thread-local access.
3. It fails if a function has such an access and calls through a pointer,
   unless a reviewed list gives the reason why that call cannot wait.

| Archive, macOS arm64 | Functions | May switch | Direct problems | Through a pointer |
| --- | --- | --- | --- | --- |
| Before, `8121f78d` | 15,473 | 148 | 13 | not checked |
| Stage 0, before the review | 15,616 | 150 | 0 | 26 |
| Stage 0 | 15,664 | 149 | 0 | 0 |

**An example of what it finds.** Of those 26, 25 cannot wait. One could:
`acquire_multi_cores`, which takes several mutexes for `sync.withLocks`. It
built a `HashSet`, whose random seed is a thread-local, and then waited for
the mutexes through the scheduler hooks. Reading the source for
`thread_local!` had missed it, and so had the prototype's script.

**Limits.** The reviewed list rests on human judgment. The check covers one
build by one compiler, so it must run on every release archive. Linux arm64
had 13 direct problems before the fix. Linux x64 has patterns and a self-test
but has not been run on a real archive.

**Also required.** `#[inline(never)]` is a request, and the compiler may
still treat two calls as one if it learns the function has no effects. The
machine-code check is what enforces the rule.

**Proves** that no direct path in this binary keeps an address across a
switch. **Cost.** Under a minute per archive plus the build it reuses. It
runs from `scripts/verify-asm.sh`, which the `native` job calls on all three
targets.

### 3. Models of the handoff

Use two tools, because each sees what the other cannot.

**Kani** checks the production functions one step at a time, for all inputs.

| Function | Contract |
| --- | --- |
| The commit after a switch | Parks, or queues exactly once. Never both. |
| `claim_runnable` | Succeeds only from `Runnable`, and leaves `Running` |
| The steal | Conserves tasks. Never returns one with `stay` above zero or one that yielded. |
| `stay` up and down | Never wraps. Ends at zero with the task. |
| Release of a held permit | Happens once on every path, including cancellation |

Extend `proof_worker_local_dispatch_and_stealing` for the new lanes. Register
the contracts in [the audit](../../../scripts/kani_contracts.py). Kani does not
explore threads, so it says nothing about memory ordering.

**Loom** runs a small program under every allowed thread order. The prototype
model had five threads: two workers, two wakers and a canceller. It was
exhaustive and took 2.2 s.

| Version of the model | Result |
| --- | --- |
| Correct protocol | Passed |
| Commit before the context is saved | "two workers ran one task" |
| Queue a task that is still parking | "two workers ran one task" |
| Drop a wake that arrives while parking | "lost or double wake" |
| Queue twice | "resumed before the save" |
| Lock-free, `Release` and `Acquire` | Passed |
| Lock-free, either side `Relaxed` | "Causality violation" |

**The important limit:** that model restates the protocol. It can drift from
the real code. If loom may become a dependency, move the state machine and
lane into a module that takes its locks from a small shim, so loom compiles the
**production** source. [Loom](https://docs.rs/loom/latest/loom/) cannot model
every `Relaxed` reordering, so keep the proposed mutexes and avoid clever
orderings.

[Shuttle](https://docs.rs/shuttle) samples random schedules, so it can cover
larger cases, such as eight workers with nested scopes. It is not exhaustive.

**Invariants, each with its own assertion:**

1. At most one worker runs a task.
2. Each wake is delivered once. None is lost and none is doubled.
3. No worker resumes a task before its registers are saved.
4. A stack is freed once, after the task's last instruction on it.
5. A permit is released once, by the task that holds it.
6. A task that must stay runs only on its own worker.

**Cost.** Seconds for each loom case. Kani cost was not measured.

### 4. The window before the context is saved

A task announces that it wants to wait while still running on its own stack.
If another worker resumed it at that moment, two workers would use one stack.

**Today's code already closes this window, and not because tasks stay.**

1. The task moves to `Parking` under the park mutex.
2. A wake or cancel that arrives now only sets `pending_wake`. It never
   queues the task.
3. The task switches to its worker's scheduler stack. Its registers are now
   saved.
4. On that stack, the worker ends the execution and then commits. The commit
   either parks the task or queues it once.
5. After the commit, the worker does not touch the task's stack or registers.

The next worker takes the park mutex before it runs the task. That lock makes
the saved registers visible, along with ordinary memory the task wrote.

So nothing new replaces staying here. But today a mistake in this order is
mostly hidden, because the same worker would have to resume the task. With
moves it is fatal. The order therefore needs its own guards:

- The assertion in `begin_execution` that a task is not already running,
  kept in release builds during the rollout.
- The loom case that commits early.
- A test build that sleeps between steps 1 and 4, to widen the window.
- A review rule: no access to the task after the commit, except to drop the
  worker's reference.

**Experience.** The prototype could commit before the switch on demand. The
unit tests passed anyway, and so did 48 stress programs with normal stealing.
Forced moves caught it in 2 of 48 programs, through the assertion. The
sleeping build was not tried and should make this reliable.

**Proves** the order for the modeled threads. **Cannot prove** the assembly
that saves the registers. That stays with the
[decoder and register checks](../../verification-report.md).
**Cost.** Seconds for the model. The sleeping build runs a small subset.

### 5. Sanitizers and Miri

| Tool | Follows a real switch? | Finds | Work needed |
| --- | --- | --- | --- |
| ASan, Linux and macOS | Yes, with Finch's existing fiber calls | Use of a freed or wrong stack | Refresh the worker record at each resume |
| TSan, Linux and macOS | Not after a move, today | Missing ordering in Rust code | Add the fiber calls |
| Miri, both borrow models | No. The switch is a stub that aborts. | Undefined behavior in the queue, state and list code | New tests that drive those parts from plain threads |

**ASan** proved useful at once. With forced moves it aborted, because a worker
whose first task arrived by a move had no stack record. Refreshing the record
cured it, and removing the refresh brought the abort back.

**TSan** must come before stage 3. Create a fiber for each task with
`__tsan_create_fiber`. Call
[`__tsan_switch_to_fiber`](https://reviews.llvm.org/D54889) just before
every switch, in both directions, and destroy the fiber when the task ends.
Let the switch carry order. The worker and the task run one after the other
on the same thread, so that order is real, and without it every reused stack
looks like a race. A handoff between two workers gets no order from this, so
TSan can still find the bug it should find.

The unit tests ran six times with forced moves and without these calls. One
run finished. Three crashed inside TSan, and two of those then hung. One
stopped after three seconds with TSan's error status, and its report was not
kept. One stopped on a race on `errno` between two ordinary host threads. It
did not involve a task and was not diagnosed.

**Limits.** Neither sanitizer instruments Finch code from Cranelift. A
race between two Finch reads is invisible to them. TSan also reports only
orders that happened in that run.

**Where.** [`scripts/test-sanitizers.py`](../../../scripts/test-sanitizers.py)
is run by hand today. Make it a nightly Linux x64 job, with forced moves, for
both tools. **Cost.** Building took about 30 s each and the unit tests 10 to
25 s each on the M4. Expect several times that on a hosted runner. The new
Miri tests join the existing `native-miri` job.

### 6. State that travels with a task

Each row becomes a stress program. Each checks its result, runs in forced
mode, and prints its number of moves.

| State | What must hold after a move | Program |
| --- | --- | --- |
| Reference counts that are not atomic | The count stays exact, because the handoff orders it | Retain and release a private graph around 1,000 waits, then check that `Drop` ran once |
| Promotion to a shared count | An object shared after a move is promoted first | Build, wait, share with children, join, mutate |
| Cycle suspects | The list follows the task | Drop cycles on each side of a wait, then check for leaks |
| Actor turns | One method at a time, including its waits | Two actors call each other's helpers with waits inside |
| Mutex and semaphore grants | A grant made to a parked task is honored or returned once | Cancel at the moment of the grant |
| Deadlines | The same limit applies on the new worker | Nested budgets that expire during a move |
| Task-local values | Same value, same nesting | Read before and after each wait |
| Inline children | They move with the parent and report to it | `par let` whose last child waits |
| Linked stacks | The bounds match the new worker | Deep recursion with a wait at each level |
| Exit actions | Each runs once | Cancel during each wait of a nested `scoped` |

Existing programs already cover part of this. `deep_codecs` and
`transfer_cycles` caught the suspect-list fault. `recursive_stacks` caught
the stack-bounds fault. The missing programs are grants with cancellation,
deadlines and inline children.

**Proves** exact results on the paths written. **Cannot prove** the absence of
a rare race. **Cost.** The 48 current programs take 2 s, or 30 s with
`--heavy`.

### 7. Foreign calls

Add a test crate with bindings that check the thread they run on.

| Binding | Expected |
| --- | --- |
| A handle that is not `Send` and stores its `ThreadId` | Every use and the final release see the same thread |
| The same handle, released, then a wait | The task moves again |
| A handle that is `Send` | The task moves while holding it |
| A future that holds an `Rc` | Every poll and the drop see the same thread |
| A `pthread` mutex held between two calls, with a guard that is not `Send` | Unlock succeeds. An error-checking mutex reports a wrong owner. |
| A call that sets `errno`, with other tasks running | The caller reads its own value |
| Rust that calls back into Finch, which waits | Aborts with today's message |
| A library with hidden thread-local state and no handle | Fails in forced mode. This documents the rule. |

**A lesson from the prototype.** The existing future test checks thread
identity but uses one worker. It passed even when `stay` was ignored. With
four workers it failed in all ten runs with the fault, in both modes, and
passed all ten without it. **Every such test needs at least two workers.**

**Proves** that `finch-bindgen` counts each kind of handle. **Cannot prove**
anything about third-party libraries. Offer forced mode to binding authors
for that. **Cost.** Seconds, in the existing Rust guide job.

### 8. Weak memory and long runs

x64 hides many ordering mistakes that arm64 exposes. Apple and other arm64
cores also differ from each other. The proposal relies on mutexes, which are
correct on all of them. The risk is an access outside a mutex.

| Run | Hosts | Length |
| --- | --- | --- |
| Before merging stage 3 | macOS arm64, Linux arm64, Linux x64 | 8 hours each |
| Nightly during the rollout | one host in turn | 2 hours |
| Before it is on by default | all three | 72 hours each, no failure |

Use normal stealing for half the time and forced moves for the rest. Change
the seed each minute. Use as many workers as cores, then twice as many, so the
OS interrupts workers at bad moments. Record moves, steals, memory and stack
counts. Memory and stacks must return to their starting level after each round.

**Proves** nothing formally. No failure in *n* independent rounds suggests
a rate below about 3/*n* with 95% confidence. **Cost.** Machine time only, but
hosted CI cannot run 72 hours. This needs our own hosts.

### 9. Faults the checks must catch

A check that never failed is not evidence. Inject each fault in a disposable
copy, as [the mutation catalog](../../../scripts/kani_mutations.json) does for Kani.

| Fault | Required catcher | Tried? |
| --- | --- | --- |
| Commit before the context is saved | Loom, and the assertion in forced mode | Yes. Loom caught it. Forced stress caught it in 2 of 48 programs. Unit tests missed it. |
| Use a cached thread-local address after a wait | Machine-code check, and forced stress | Simulated by writing bounds to the old worker. Bus error in 3 forced programs, and in 1 with normal stealing. Unit tests missed it. |
| Steal a task that must stay | Future test with four workers | Yes. 10 of 10 runs in both modes. The original test missed it. |
| Suspect list left on the old worker | Forced stress | Yes. Two programs failed. Unit tests and normal stealing missed it. |
| ASan record not refreshed | ASan in forced mode | Yes. Two test programs aborted. |
| Skip the ordering on handoff | Loom, then TSan | Loom only, in the model. TSan needs fibers first. |
| Resume while still parking | Loom, and the assertion | Loom only |
| Free a stack to the wrong pool, or twice | Kani, ASan | No |
| Release a permit twice | Kani contract, grant program | No |
| `stay` not lowered | Test that the task moves again | No |

Normal stealing caught only two of the first four faults. **Forced mode is
therefore required, not optional.**

Extend the catalog to run a named test as well as a Kani harness. Each entry
states the expected message, and the run checks both the fault and the
restored source. **Cost.** One build and one targeted test for each fault.
The seven that need no Kani should fit one nightly job. Kani cases join
`mutations-1` to `mutations-3`.

### 10. Performance gates

Measure on a quiet host with one worker, two, four and all cores. Use at
least 20 interleaved runs. Compare medians, and the worst run as well. The
prototype numbers came from a busy host and **cannot serve as the baseline**.

| Measure | Limit against today |
| --- | --- |
| Spawn and join | At most 3% slower |
| Wait and wake, one task | At most 5% slower |
| Yield | At most 5% slower |
| Uncontended lock | At most 2% slower |
| Contended lock, 2 to 100 tasks | Median at most 10% slower, and the worst run no worse |
| Socket round trip | At most 5% slower at p50 and p99 |
| Any case with one worker | At most 2% slower |
| Memory for each waiting task | At most 64 bytes more |
| CPU when idle | No measurable change |

| Gain required with all cores | |
| --- | --- |
| Burst after a wait | At least 2 times faster |
| Uneven I/O | At least 2 times faster |
| Light tasks beside a busy one | At least 4 times faster, p99 no worse |
| Server with long connections | Throughput and p99 no worse at any size |

On the busy host, `spawn`, `yield` and local socket round trips showed no
difference beyond noise with the final prototype. **The contended lock still
fails its gate** unless [a time threshold](#the-contended-lock) is allowed.

Run the [runtime profile](../../../scripts/profile-runtime.py) as well, to see
thread creation and stack reuse. **Proves** the result on these programs and
hosts only. **Cost.** About an hour on each host, by hand before each stage.
Shared CI is too noisy for limits this tight.

### 11. The switch and the default

`FINCH_TASK_MOVES` accepts `off`, `on` and `force`. `FINCH_TASK_MOVES_SEED`
picks the workers in forced mode. Any other value stops the program at
startup with a message. With `off`, started tasks use the lane that
only their worker reads. That is today's behavior.

Keep `off` for at least two releases after the default changes. Run the
workspace tests in both `off` and `on` during that time. Then delete
it, because an untested switch is a second scheduler to maintain.

**It may be on by default when all of these are true:**

1. Forced mode passes for every suite, on three platforms, in both profiles,
   for 30 nights in a row.
2. The machine-code check passes on three platforms.
3. Loom compiles the production handoff code and passes.
4. The Kani contracts pass, and each fault in the table is caught.
5. ASan and TSan pass with forced moves, with no suppression for the scheduler.
6. The 72-hour runs finish without a failure.
7. Every performance gate passes, including the contended lock.
8. The binding rule is in the guide, and our own bindings follow it.
9. `finch-wisps` has run with moves on for two weeks.

One unexplained failure restarts the count. A crash that cannot be explained
turns the default back to `off`.

### What remains unproven

No tool checks the whole path at once. Kani sees one
thread. Loom sees a small number of threads and no assembly. The sanitizers
see only what ran. The machine-code check sees only one build. Hidden
state in a third-party library is outside all of them. The switch exists
because of this gap.

## Staged plan

Each stage lands alone, and each is useful or harmless without the next.

| Stage | Contents | Turned off by | Done when |
| --- | --- | --- | --- |
| 0 | Thread-local access functions and the machine-code check | Not needed. No behavior change. | Check passes on three targets |
| 1 | Suspect lists and delayed cleanup on `Task`, ASan record, TSan fibers | Not needed. No behavior change. | Sanitizers pass with moves off |
| 2 | `stay`, the binding tests and the guide rule | Counted but not used | Counts return to zero in every suite |
| 3 | Stealing after a wait, and forced mode | `FINCH_TASK_MOVES=off`, the default | A short forced run is in CI, and each fault that was tried is caught |
| 4 | On by default | `FINCH_TASK_MOVES=off` | The list in item 11 |
| 5 | Moves at preemption points | A separate decision | A new RFC with its own measurements |

Stages 0 and 1 are worth doing even if the rest is rejected. They remove a
hidden dependency on staying and make the sanitizers stronger.

## Unresolved questions

1. Is a documented rule enough for Rust libraries with hidden thread-local
   state? The alternative is a `finch.toml` key that makes a binding stay.
2. A handle that is not `Send` silently keeps its task in place. Should
   `finch check` mention it, or is the trace enough?
3. Should a future that is `Send` be allowed to move during a call? It would
   help long calls, and it would weaken a promise in the guide.
4. What slowdown is acceptable for a contended lock? This RFC proposes 10%.
5. May the default policy use a time threshold such as 100 µs? The only
   policy that has kept up on a contended lock, in one run of two, needs one.
6. May `finch-rt` take loom as a development dependency?
7. Which hosts can run the 72-hour tests, and how much nightly CI time is
   acceptable?

**Resolved.** Forced moves are wanted as a test mode. The switch is
`FINCH_TASK_MOVES` with `off`, `on` and `force`, and `off` is the default.
