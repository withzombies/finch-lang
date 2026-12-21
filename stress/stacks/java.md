# OpenJDK stack regressions in Finch

[Java virtual threads](https://openjdk.org/jeps/444#Memory-use-and-interaction-with-garbage-collection)
store suspended frames in heap chunks and can resume on a different
[carrier thread](https://openjdk.org/jeps/444#Scheduling-virtual-threads).
[Finch links guarded segments](../../guide/src/green-threads.md#deep-inputs-and-the-call-stack).
A parked task keeps its frames at their original addresses. Its
[worker](../../crates/finch-rt/src/sched/worker.rs) can run another task,
but the first task resumes on that same worker. Only tasks that have
yet to start can be stolen.

## Inherited bindings and deep returns

- [JDK-8298400](https://bugs.openjdk.org/browse/JDK-8298400) surfaced
  during a scoped-value stress test. The [HotSpot fix](https://github.com/openjdk/jdk/commit/1c84050610e778010a2ce3a25d48fceee87af6cc)
  handles a pending exception when saving frames fails. Testing the
  lifetime of [Finch task-scoped values](../../guide/src/stdlib/tasks.md#task-scoped-values)
  exposed a different failure. A child that outlived 8,192 nested
  bindings exhausted its stack during final release.
- In [java_scoped.finch](java_scoped.finch), the parent sleeps at the
  deepest call and launches a child into an outer scope. The parent yields
  and checks each restored value on its way back to the default of zero.
  Only then may the child read its inherited value of one. The child
  owns the last reference to the whole chain. The program must print
  `ok java_scoped depth=8192` or, with `--heavy`, `ok java_scoped depth=32768`.
  [Snapshot destruction](../../crates/finch-rt/src/scope/context.rs) now
  detaches one predecessor at a time and stops at a shared node. Unit
  tests drop a chain on a 64 KiB thread and race the last two owners,
  checking a weak reference to the oldest node.
- [JDK-8309646](https://bugs.openjdk.org/browse/JDK-8309646) reported a
  timeout even after a success message. The [Finch stress runner](../../crates/finchc/tests/stress.rs)
  requires a successful exit within a deadline in both profiles.
- [JDK-8398145](https://bugs.openjdk.org/browse/JDK-8398145) reports a
  failure on resume after yielding near the stack limit.
  [JDK-8283286](https://bugs.openjdk.org/browse/JDK-8283286) concerns
  restoring the reserve after a park. Finch's [segment tests](../../crates/finch-rt/src/sched/segments.rs)
  check one byte on either side of the reserve. On one worker, 32 tasks
  yield, sleep on nested segments, update a caller's slot and check its
  address and the restored bounds. [Recursive calls](../recursive_stacks.finch)
  also grow again after a wait and check cleanup order on cancellation.
  The byte-boundary test uses synthetic bounds. Native call depth varies
  with the target and optimization level.

## Wakes, timers and worker progress

- In [JDK-8369227](https://bugs.openjdk.org/browse/JDK-8369227), a timed
  park followed by an untimed park could strand a thread when a timeout
  raced with an [explicit wake](https://github.com/openjdk/jdk/commit/f83918c692143802f2e94bed72dfe7121d1742f9).
  [JDK-8377411](https://bugs.openjdk.org/browse/JDK-8377411) corrected
  [the test](https://github.com/openjdk/jdk/commit/996ca4b44bff2f782b775ee7ca496544e5982774),
  which always selected the pinned case.
  [java_stacks.rs](../../crates/finch-rt/tests/java_stacks.rs) verifies
  the worker count, runs with one and two workers and disables spares.
  It lets a sleep expire or cancels it, then waits for a second, untimed
  park. A peer injects the old timeout directly into the parking state
  machine. The task must stay parked with its enqueue count unchanged.
  The current wake must resume the task on its original worker. Both
  tasks must finish exactly once.
- [JDK-8321270](https://bugs.openjdk.org/browse/JDK-8321270) lost a
  parking permit on yield. The early-wake case in the same test signals
  a [bridge waiter](../../crates/finch-rt/src/sched_bridge.rs) before
  yielding. Its reply must survive. A retired handle cannot signal the
  next wait. The [parking tests](../../crates/finch-rt/src/sched/park.rs)
  separately cover a wake during the switch, before the scheduler owns
  the saved context.
- [JDK-8314759](https://bugs.openjdk.org/browse/JDK-8314759) concerns
  very long waits. [JDK-8370887](https://bugs.openjdk.org/browse/JDK-8370887)
  concerns deadline order after removal. Finch's [timer tests](../../crates/finch-rt/src/sched/timers.rs)
  check equal maximum deadlines, identifier exhaustion, cancellation
  from a callback and an earlier deadline interrupting a sleeping reactor.
- [JEP 491](https://openjdk.org/jeps/491) separates monitor ownership
  from the carrier. In [Finch's two-worker test](../../crates/finch-rt/tests/integrated_runtime.rs),
  24 tasks yield while holding both account locks. The balances must
  still total 20,000. [Grant tests](../../crates/finch-rt/tests/sync_and_scopes.rs)
  cancel a waiter after assignment and before its body starts. The next
  waiter must acquire the lock. This checks cleanup on a supported Finch
  exit, distinct from Java's [overflow during lock ownership](https://bugs.openjdk.org/browse/JDK-8318888).
- [JDK-8334574](https://bugs.openjdk.org/browse/JDK-8334574) reports
  stalled concurrent socket operations. [Socket handoff](../socket_handoff.finch)
  cancels one of three readers and checks both remaining bytes and a
  sentinel. [Scheduler tests](../../crates/finch-rt/tests/sched_and_io.rs)
  check that a blocked foreign call releases an execution permit so
  queued tasks, a timer and a socket can progress. [Rust future tests](../../crates/finch-rt/tests/rust_futures.rs)
  poll 48 calls on one worker, cancel half and deliver late wakes.

## Frame sizes, guards and lifetimes

- [JDK-8291972](https://bugs.openjdk.org/browse/JDK-8291972) copied
  arguments twice on resume. [JDK-8143817](https://bugs.openjdk.org/browse/JDK-8143817)
  missed platform call space. [Code generation tests](../../crates/finch-codegen/src/lower/stack/tests.rs)
  count the caller plus its deepest unchecked path. Recursive, indirect
  and oversized calls retain entry checks. A [256 KiB value](../../crates/finchc/tests/stress.rs)
  must survive a yield with both ends intact. [arm64](../../crates/finch-rt/src/sched/context_arm64.rs)
  and [x64](../../crates/finch-rt/src/sched/context_x64.rs) tests check
  saved registers and alignment across switches and native calls, related
  to [JDK-8248845](https://bugs.openjdk.org/browse/JDK-8248845) and
  [JDK-7148486](https://bugs.openjdk.org/browse/JDK-7148486).
- [Large pages](https://bugs.openjdk.org/browse/JDK-8013398),
  [stack cache growth](https://bugs.openjdk.org/browse/JDK-4139555)
  and [concurrent reclamation](https://bugs.openjdk.org/browse/JDK-1239486)
  have distinct checks. The [allocator test](../../crates/finch-rt/src/sched/stack.rs)
  checks host guard size, alignment and both writable ends. The segment
  tests count two new mappings over 10,000 nested crossings and require
  fresh mappings for oversized frames. [Kernel traces](../../scripts/runtime_traces/README.md#check-linked-stacks)
  check guards and releases by address on Linux and in aggregate on macOS.
- [JDK-8173817](https://bugs.openjdk.org/browse/JDK-8173817) and
  [JDK-8249217](https://bugs.openjdk.org/browse/JDK-8249217) involved
  stack exhaustion in Java's process reaper. In Finch even starting a
  helper can consume substantial native stack. [Blocking worker startup](../../crates/finch-rt/src/sched/blocking_pool.rs)
  and [process setup](../../crates/finch-rt/src/batteries_sys/process_rt/os_impl.rs)
  use the worker's native stack. The task returns to its own stack
  before waiting for results. [native_startup.finch](native_startup.finch)
  varies recursion depth, reads an empty file, checks captured and
  interactive child output, then yields and checks the sum on return.
- [JDK-8334763](https://bugs.openjdk.org/browse/JDK-8334763) shows why
  [AddressSanitizer can invalidate a stack address check](https://github.com/openjdk/jdk/commit/b4df380f1a4587247a843fe28ae041265f7cfc29).
  A local may reside on a fake stack for use-after-return detection.
  Finch [reports stack switches](../../crates/finch-rt/src/sched/asan.rs)
  to the sanitizer. In an instrumented build the nested segment test
  looks up the physical frame for its bounds check and independently
  verifies that the local's address stays stable across suspension.
- HotSpot found [stale references](https://bugs.openjdk.org/browse/JDK-8298376)
  and [concurrent stack inspection during resume](https://bugs.openjdk.org/browse/JDK-8329088).
  Finch uses ARC. A parked frame must keep its references alive until
  the last use. [Actor references](go_roots.finch) must survive collection
  of an unrelated cycle. [Pending cleanups](go_deferred.finch) check weak
  invalidation and final release on success, error and cancellation.

## Compiler and library recursion

- [Long expressions](https://bugs.openjdk.org/browse/JDK-4333348),
  [nested types](https://bugs.openjdk.org/browse/JDK-8384242) and
  [cyclic bounds](https://bugs.openjdk.org/browse/JDK-8389044) can exhaust
  a compiler's own stack. Finch's [diagnostic tests](../../crates/finchc/tests/compiler_diagnostics.rs)
  check excessive nesting (`E0126`), supertrait cycles (`E0376`) and
  growing specializations (`E0378`). They also accept wide inputs and
  recursion that reuses type arguments.
- [Native graph traversal](https://bugs.openjdk.org/browse/JDK-8350148),
  [sorting](https://bugs.openjdk.org/browse/JDK-6896573) and
  [pattern matching](https://bugs.openjdk.org/browse/JDK-8260866) can
  consume stack even with a shallow caller. Finch tests [release a
  100,000-node chain](../../crates/finch-rt/tests/memory_and_collections.rs),
  [parse deep and truncated documents](../deep_codecs.finch), [sort
  reversed inputs](../sorting.finch) and [match after a pattern error
  below live recursive calls](erlang_terms.finch).

## Review scope and limitations

The December 2026 review screened titles from four overlapping public
[OpenJDK bug tracker](https://bugs.openjdk.org/) searches and 68
[OpenJDK commit](https://github.com/openjdk/jdk/commits/master/) subjects.

| JDK Bug component | Any matching summary term | Records |
| --- | --- | ---: |
| `hotspot` | `stack`, `stackchunk*`, `StackOverflow*`, `StackGuard*`, `stackbang*` | 724 |
| `hotspot` or `core-libs` | `virtual thread*`, `VirtualThread*`, `continuation*`, `continuation`, `stack chunk*`, `stackchunk*`, `freeze`, `thaw`, `yield` | 429 |
| `core-libs` | `StackOverflow*`, `stack overflow`, `stack size` | 106 |
| `tools` | `StackOverflowError`, `stack overflow` | 198 |

The searches returned 1,427 distinct issue IDs. Removing duplicates,
reports marked incomplete, irreproducible or nonissues, and repeated
titles left 912 titles for comparison. These counts include unrelated
uses of words such as “yield” and reports without confirmed fixes.
The links above identify representative reports, including a related
timer issue found through the discussion of JDK-8369227. Title searches
can miss reports that use different terminology.

Finch has no HotSpot deoptimization, relocation of signed return addresses
([JDK-8287325](https://bugs.openjdk.org/browse/JDK-8287325)), JVM debugger
[stack walks](https://bugs.openjdk.org/browse/JDK-8398467) or Java heap
[dumps](https://bugs.openjdk.org/browse/JDK-8299426).
[JDK-8285196](https://bugs.openjdk.org/browse/JDK-8285196) attributed
a deadlock to the carrier. Finch's [actor cycle diagnostics](../../crates/finchc/tests/actor_cancel_cycles.rs)
must identify the calls involved by source location. This does not
establish that an external profiler can unwind a linked stack.

These are Finch regressions for ordinary returns, errors and cancellation.
They do not run the JDK tests or establish recovery from exhausted memory
or unchecked native stack overflow.
