# Finch runtime workloads

Run the [trace commands](../../README.md#trace-the-runtime) from the repository
root. Use `--suite scopes` for cancellation or repeat `--case` to select
individual workloads. Every selection includes `idle`. To compare two
builds, save each executable separately and use `--executable PATH` with
the same choices and tracer on the same host.

## Check progress and cleanup first

The [scope tests](src/structured.finch) use counters to wait for a task
to enter its body. A task that never started cannot prove that cancellation
interrupted a wait. The tests check the result, cleanup count and whether
any code after the cancelled wait ran. The watchdog catches a missing wake.

| Case | What must happen |
| --- | --- |
| `skipped` | An already cancelled token skips the body on all 2,000 attempts. Separately, let `acquire` cancel its caller. The body must never run and cleanup must receive the handle exactly once. |
| `cancel` | Eight branches each start eight sleeping children. Each inherits the branch's scoped value. Cancelling the root twice drains all 64 leaves, interrupts the parent at the join and leaves the next wait usable. |
| `shared` | Four callers cancel the same token after all 64 independent boundaries enter. Every body cleans up once. Each caller can still use a fresh token. Repeat four times. |
| [`mailbox`](src/pressure.finch) | Hold one actor turn. Cancel 96 clients competing for 64 waiting slots, then cancel the holder. Its earlier write must remain and no cancelled request may enter. |
| [`permits`](src/pressure.finch) | Cancel 32 clients before, during and after a semaphore handoff. Check that the one permit is usable exactly once and both locked values are unchanged. |
| [`slots`](src/slots.finch) | Keep one pool slot busy. Cancel four batches of 64 waiting clients. No initializer or next statement may run. Each client cleans up once, the holder stays active and one fresh request succeeds after the holder stops. |
| [`mixed`](src/mixed.finch) | Cancel a scope with a TCP read, a UDP receive, a child waiting for output and a pending Rust future. Drain all four before returning. |
| `sibling` | A child fails through `?` while the parent joins a sleeping sibling. The parent gets the original error after cleanup. |
| `loop` | Interrupt a busy sibling, a busy parent and a filter that accepts nothing from `0..<Int.max`. Try the filter inline and in a buffered producer. Even on one CPU the failing child must get a turn and its error must reach the caller. |
| `race` | Alternate which side wins `parRace`. The loser must finish cleanup before the caller sees the winner. |
| `timeouts` | Retire 256 long deadlines on early success. Use short deadlines for a long sleep and a busy loop. Both report `.expired` and the parent regains its original budget. |
| `late` | Cancel a Rust timer after registration. Drop its borrowed input on the original worker and fire its old waker twice during a new wait. The fresh timer must reach its deadline. It can finish during registration or after one pending poll. |
| `groupcancel` | Cancel a Rust `TaskGroup` with 32 completed values and 32 waiting timers. Check all 64 borrowed inputs on drop and fire every old child waker twice during a fresh wait. Repeat 32 times. |
| [`prefix`](src/prefix.finch) | Take four ordered values from a huge range with two items in flight and one pool slot. Check both results and the upper bound on work after stopping. |

## Other suites

| Suite | Workloads |
| --- | --- |
| `workers` | `tasks` joins 2,000 short children. `stacks` yields at depth 1,024 on 128 descents. `actor` counts 2,048 turns from eight clients. `sleep` waits a second. `signals` waits with an active signal subscription and then without it. |
| `futures` | Compare a Rust function (`direct`), an immediately ready future (`ready`) and two notifications in one poll (`wake`). `external` asks a dedicated Rust thread to wake the original worker. `timer` and `group` check one long timer and 128 grouped timers. |
| `pool` | `slow` deliberately sleeps inside a synchronous call. `blocking` declares the call blocking in the manifest. `pool` submits work from a Rust future. `rustfile` checks the contents of 128 reads through the Rust SDK. |
| `io` | `file` alternates aliases on one shared cursor across a UTF-8 boundary. `reader` reads 2,048 buffered lines. `socket` reads 2,048 TCP lines. `udp` exchanges 256 datagrams in each direction. `process` sends 64 requests to `cat`. [`pipes`](src/mixed.finch) cancels a writer with a full pipe and a capture with no output. |

See the [Finch entry point](src/main.finch), [transport cases](src/transport.finch)
and [Rust adapter](callbacks/README.md).

Two more worker cases exercise [recursive calls](src/recursion.finch).
`tails` descends 1,025 levels both directly and through a forwarded
`par let`. A four-field result checks that every argument swap reads
the old pair. `forks` counts 1,024 leaves with one slot, then four.
Compare `mmap` to `idle`. The count is cumulative, so even a four-slot
pool can map more than four stacks as tasks finish and others start.

The [`rearm` I/O case](src/transport.finch) opens eight TCP connections in
sequence. On each connection it times out a read, starts another reader
and checks the next line. It repeats this three times. The peer delays
each write to exercise registration, cancellation and handoff even on
fast loopback devices.

## Stress cancellation and joins

Run `--suite bursts` separately. These cases deliberately keep thousands
of stacks live. On Linux, `--stack-check` runs a second pass to record
the mapping, guard and release of each stack.

| Cases | What must happen |
| --- | --- |
| [`stop500`, `stop5000`, `repeat5000`](src/bursts.finch) | Wait for 500 or 5,000 children to enter the same cancellation boundary. Four callers cancel it. Every child must clean up once and finish another timed request with its original scoped value. The last case repeats three times. |
| [`joins128`, `joins5000`, `joins4x`](src/bursts.finch) | Start two groups of 128 or 5,000 children through forwarding helpers. Move the inner counter after its join while the outer group is still parked. Cancel that group, join it and move its counter. The last case repeats four times. |
| [`mixed256`, `mixed4096`](src/deadlines.finch) | Run four waves of 256 or 4,096 requests. Equal numbers must cancel, expire, fail with a typed error and succeed. Check cleanup for every acquired resource, then check a fresh deadline and scoped value in each caller. |

## Read the counts

Linux uses `strace -f -c`. Counts include startup, workers and subprocesses.
On macOS, the default DTrace probes count entries in `libsystem_kernel.dylib`.
Pass `--kernel` on a host with the `syscall` and `mach_trap` providers to
count kernel entries directly. Mach trap names start with `mach:` in the
report. The kernel reports `bsdthread_create` for a thread creation and
`psynch_cvwait` for a condition wait. The library uses `__bsdthread_create`
and `__psynch_cvwait`. Both sets of names participate in the checks.

By default both macOS measurements start when Finch reports that it is
ready. They include the final handshake read and exclude earlier startup
and subprocesses. `--kernel --from-exec` includes both. `child:` entries
break down the totals. Count them only once.
Two wrappers can call one another. Adding their counts can double-count
one syscall. Compare the same operation within one tracing method.

On Linux, `--check` also reruns `late` and `groupcancel` when selected
with the default backend. After the kernel writes to the wake descriptor,
`strace` holds the calling thread for 12 ms. This gives the reactor time
to finish the new 3 ms timer before the worker checks for a reply.
These extra runs stay out of the syscall counts. The [trace guide](../../../scripts/runtime_traces/README.md)
explains how to test the same ordering on macOS with `--timer-race`.

The JSON file contains raw counts. `--check` allows headroom above `idle`
for scheduling differences. For example, a large jump in `mmap` for
`tasks` can reveal a lost stack cache. A large increase in `futex` or
`kevent` during `timer` can reveal workers polling for work. A failure
retains the counts for review. Treat elapsed time under a tracer as
instrumentation overhead. Measure throughput in separate, untraced runs.
