# Finch decisions from the Gemini conversation

The current [design decisions](decisions.md) supersede the earlier
syntax and sequencing here. The record uses current trait terminology.
The local transcript preserves the original wording.

This is a historical record of *Async-First Native Languages*, December
2026. It covers all 66 exchanges in order of topic. Numbers refer to the
local transcript in `archive/gemini.txt`, counted from 1. The transcript
includes the original examples, pseudocode, and proposed layouts. This
record can be read independently of it.

**Direction** identifies an explicit preference or project goal.
**Proposal** describes a mechanism explored with Gemini. **Open** marks a
choice the conversation did not settle. **Review** identifies a later
qualification from this book. An enthusiastic answer or a request to see
code did not by itself ratify a design. The [current plan](plan.md)
supersedes the historical sequence at the end of this record.

## 01–06, 22, 51–52, 61 · Why build Finch?

**Name.** The project was named Finch in exchange 61. The examples
proposed the file extension `.fnch`.

**Direction.** Build an ahead-of-time compiled applications language with
a runtime, a rich type system, and lightweight tasks. Go is the usability
and build-speed reference. Swift supplies much of the surface syntax and
value model. Erlang motivates isolated work. Rust motivates checked
abstractions and native interoperation. Favor traits over inheritance.

The search considered Go extensions and transpilers (Borgo, Dingo, GALA),
native alternatives including Inko, Pony, and Crystal, and the possibility
of a universal `await`. The design converged on owning the compiler and
runtime so that task suspension, value semantics, and isolation could be
designed together. Use ordinary calls for sequential work. Express the
point where work overlaps explicitly. A VM, separate async function types,
and a dependency on the Go runtime fell outside the chosen direction.

The historical feasibility discussion distinguished older ideas such as
fibers, channels, and ARC from the challenge of integrating isolation,
modern native tooling, and scalable I/O. Nim's cycle management, Koka and
Lean's reference-count optimizations, and Pony's capabilities were design
references. No competitor survey decides feasibility.

**Costs accepted for investigation.** Runtime dependence rules out a
bare-metal focus. Watch allocation throughput, pauses due to cascading
destruction, conservative alias diagnostics, copying of large values,
FFI overhead, cross-task cycles, specialization bloat, and instruction-cache
pressure. Fast builds and C/Rust-level performance were ambitions. No
benchmarks were run in the conversation.

## 07–13, 44–45, 63 · Native stacks and foreign calls

**Proposal.** Use ordinary native calls on a stack per green thread.
Considered large virtual reservations with lazy commitment, split stacks,
heap activation records, and copying live stacks. Reservations consume
address space and OS resources, splits risk repeated boundary crossings,
and heap frames add allocation pressure. The preferred experiment was
contiguous copying with restrictions on references into the stack.

- Keep local scalars and value aggregates on the stack. Forbid escaping
  interior addresses such as `&local`. Use heap storage for captured
  mutable state and copy-in/copy-out for mutation of value receivers.
  Last-use moves and copy-on-write (CoW) were intended to reduce copies.
- Begin with fixed 64 KiB stacks. Later try 2 KiB, doubling on growth.
  Reserve a 512 B to 1 KiB guard area. Store the guard at offset zero of
  the task record. Candidate task registers were x86-64 `r14` and AArch64
  `x28`. Check space at function entry. Consider eliding checks for bounded
  leaf frames. A sentinel guard value would request cooperative preemption.
- Save registers and switch to the worker stack before allocation.
  `rt_morestack` would copy active bytes to the high end of the new stack,
  relocate saved state, restore the guard, and retry the prologue.
  The sketches disagreed on whether the saved frame chain needs adjustment.
- Route C and Rust calls through `rt_ffi_call` on a normal worker stack
  (8 MiB in the example). Explicitly identify blocking calls. Save and
  restore task state around callbacks. Consider a monitor for long calls
  much later. The suggested 10–15 ns switch cost was an estimate.

**Review.** Source restrictions alone cannot justify copying native frames.
Account for spills, frame links, ABI temporaries, unwind information,
callbacks, target register allocation, stack alignment, and large frames.
A call-free loop also needs a fairness poll. Keep the first stacks fixed
and guarded. Defer callbacks and stack copying.

## 14–21, 49–50 · Values and data-race freedom

**Direction.** Provide structs, associated-value enums, exhaustive matches,
traits, nil handling, and ergonomic error propagation. Aim for safe
shared-memory concurrency without requiring application lifetime
annotations. A runtime race detector alone cannot provide that guarantee.

**Proposal.** Use `let` and `var`, explicit function boundaries, local
inference, CoW arrays and strings, and mutable reference classes. Model
absence with optionals. The discussion explored result enums, throwing
calls, and user-written exit actions. The latter were dropped in favor of
scoped ownership. Keep mutation separate from permission to transfer.

1. Derive `Send` structurally for safe values. Permit sharing of deeply
   immutable objects and trusted synchronized containers. Default mutable
   classes and erased values to task-local. A fixed binding can refer to a
   mutable object.
2. Use region isolation in preference to a pervasive capability or
   lifetime system. An ordinary parameter may be mutated locally but stays
   connected to its caller. A `sending` parameter receives a disconnected
   region. A `-> sending T` result promises disconnection on return.
3. For `Channel<sending T>`, consume the entire reachable local region
   on send. The receiver obtains a fresh disconnected region. Aliases in
   enums, arrays, closures, or other variables lose access together.
   This permits handoff without deep copying.
4. Track non-shareable values per function in a union-find partition.
   Start regions as disconnected or caller-isolated. Merge on assignment,
   storage, capture, and conservatively across normal call arguments and
   results. Caller attachment wins. Require disconnection to transfer,
   then mark the region transferred. Use a worklist at branches and loops,
   taking possible aliasing and transfer from either path. Distinguish a
   fresh allocation on each iteration from sending one value repeatedly.

**Open.** Specify failed sends, conditional transfers, closure escape,
foreign storage, and the exact capabilities for protected state. The
[isolation chapter](isolation.md) proposes initial restrictions.

## 20–21, 23–30, 58–59 · Using concurrency

**Direction.** The preferred surface was `par let`. Most code stays
sequential. Any ordinary function, including a higher-order callback, may
suspend. A call does not launch work by default. Avoid requiring task
handles, futures, cancellation tokens, or context parameters throughout
the program.

**Proposal.** Launch immediately at the declaration, join implicitly on
first read, and scope every child. On failure or early exit, cancel unused
siblings, wake blocked operations, drain the scope, and honor deferred
cleanup. Inherit deadlines with `withTimeout`. Explore `withScope`,
bounded `parMap`, and `parRace` for dynamic sets of work. Model actors
as a task owning state and serving a mailbox. No actor keyword is needed
for the first design.

Lower each child to a heap box for captures, result, error, and completion
state, with a generated entry thunk. Register it with a scope. Join by
parking the parent and waking it on child completion. Use explicit error
returns and cleanup blocks for `rt_scope_cancel` and `rt_scope_drain`.
The early pseudocode put some scope and error state on the parent stack.
That conflicts with relocation if a child retains a pointer to it.

**Library patterns.** A server accepts connections under a scope. A request
overlaps slow database work with CPU work, inherits a deadline, and returns
the connection in cleanup. A pool owner can receive checkout requests with
reply channels, then transfer exclusive connections back and forth. Use
atomics for small counters, ownership channels for resources, and scoped
`Mutex<T>` or possibly `RwLock<T>` for shared state.

- Track lock ownership by task. Acquire via a fast atomic path or a
  parked queue. Keep normal acquisition non-cancellable so teardown can
  acquire locks. Consider a timeout or try-lock alternative. Always unlock
  on unwind. Copy a value snapshot inside the lock, then do I/O outside.
  To avoid partially committed changes, stage a value and commit on success.
- Options included debugging waits while locked, a local `@nonblocking`
  restriction, ordered `withLocks`, reentrant acquisition diagnostics, and
  wait-for graph inspection. Deferring preemption while `locks_held > 0`
  was suggested to reduce convoys. It risks starvation.
- Mask cancellation for essential cleanup. Explore a bounded grace period
  for rollback that must perform I/O. Instrument parked task stacks, wait
  reasons, and CPU attribution for debugging and profiling.

**Open.** Failure precedence, unread results, and exact cleanup order were
not settled. The [parallelism chapter](parallel.md) offers a testable rule.
A scoped mutex still allows deadlocks. A pool must prevent a connection
from escaping its lease. The dashboard sketch sharing one checked-out
connection across children requires a shareable driver or separate checkouts.

## 30–39, 55–57, 62 · Memory management

**Direction.** Choose ARC over a tracing collector as the primary lifetime
mechanism. Avoid needing a global scan of parked task stacks. Retain value
semantics while reducing copying. Local cycle collection and fast local
reference counts were proposed optimizations.

**Biased ARC proposal.** Begin with plain single-task counts. Compare
static type-directed atomic counts with a per-object mode. The preferred
sketch encoded local owners as positive, shared owners as negative, and
death as zero. At publication, `rt_make_shared` would promote the reachable
graph once. A handoff with no remaining aliases could preserve local mode.
A local container can still hold shared children. Each child uses its own
mode. Shared retains used relaxed atomics and releases used release
ordering with an acquire fence on final release.

**Review.** Do not port the plain sign test on a concurrently modified
count. Every concurrent access needs a consistent synchronization scheme.
The first concurrent implementation should use atomic counts throughout.
Reverting to local mode, unique-buffer mutation, publication, and traversal
of cyclic graphs each require a separate argument.

**Cycle proposal.** Build a strong-reference type graph. Use strongly
connected components and self-edges to identify possible cycles. Consider
generic instantiations, closures, containers, and unknown dynamic payloads
conservatively. Keep acyclic decrements on a short path. For local cyclic
objects try Bacon–Rajan trial deletion.

1. Buffer a possible root once after a non-final decrement (purple).
2. Traverse and trial-subtract internal edges (gray).
3. Restore counts for externally reachable objects (black). Classify
   unreachable candidates as white and reclaim each once.
4. Flush candidates at a threshold, at task exit, and before a potentially
   cyclic transfer. Ensure buffered pointers remain valid during destruction.

Weak links were proposed for back edges and cycles through shared containers.
A task-local collector cannot settle those shared cycles. Candidate lifetime,
finalization, cross-task edges, and transfer during collection need a model
before claiming automatic collection.

**ARC optimizations.** Infer borrowed parameters, move on last use, remove
balanced retain/release pairs, and hoist redundant operations out of loops.
Initially retain explicit operations in development builds. Verify changes
against exceptional exits and observable destruction before enabling them.

## 39–43, 46–49 · Traits and fast builds

**Proposal.** Use a
separate `impl P for T` for a struct, enum, or class. Permit conditional
conformance eventually. Check generic bodies once against declared bounds.
Require argument and return types at function boundaries, infer locally,
and avoid global overload search. Explore trait-based operators.

- Specialize value types. Consider sharing generated bodies for compatible
  reference layouts, separating cyclic from acyclic references when needed.
  Compare with witness passing to manage compile time and binary size.
- The original shorthand for static dispatch was dropped. Use named
  generics and `any P` for a heterogeneous
  value. The proposed 64-bit existential contains three payload words and
  a table pointer. Store class identity in word zero, small suitably aligned
  values inline, and larger values in a CoW box. Forward copy, destroy,
  sharing, child visitation, and method calls through the table.
- A mutating thunk takes the payload by value and returns its replacement.
  Respect uniqueness for boxes and preserve class identity. Restore a
  valid receiver even on failure. Erasure drops shareability unless
  `any P & Send` explicitly preserves it.
- Keep package imports acyclic. Allow implementations in the package owning
  the trait or nominal type. Reserve blanket implementations for the
  trait owner, exclude specialization, and use local wrapper types for
  foreign pairs. Check overlap before allowing blanket implementations.
- Cache signatures, layouts, conformances, and isolation/cycle facts in
  binary `.meta` summaries. Check independent bodies in parallel. Private
  edits should have a small rebuild footprint. Specialized generic bodies
  require additional dependency tracking.

## 53–57, 60–63 · Compiler and ABI sketches

**Proposal.** Use a Rust recursive-descent front end and typed non-SSA
control-flow IR (MIR). Keep projections on local slots and exclude an
address-of-local instruction from source lowering. Let Cranelift build SSA,
emit an object in process, then link a runtime archive. Candidate linkers
were lld and mold. Cranelift was the development backend. LLVM was an
optional later release backend.

| MIR component | Operations explored |
| --- | --- |
| Operands and places | Copy, move, constant, local, field, index, variant projection |
| Computations | Unary and binary operations, aggregates, class allocation, discriminant, uniqueness, existential boxing |
| Statements | Assignment, retain, cyclic or acyclic release, promote, flush suspects, end storage |
| Terminators | Jump, integer switch, call with success and cleanup edges, return, unreachable |

The C prototype gave way to a Rust runtime with a shared `finch-abi`
crate, `finch-rt` static library, and `finchc`. The runtime sketch preferred
`no_std`, libc, explicit C exports, and aborting panics. Modules covered
entry, ARC, task records, scheduler, assembly, and network polling. Avoid
creating exclusive Rust references to aliased headers.

**Candidate 64-bit layout.** A 16-byte header held a signed count and an
aligned descriptor pointer with two color bits and one buffered bit. A
descriptor supplied size, cyclic/shareable flags, destroy, visit-children,
and promote hooks. Generate lifecycle hooks by walking fields, releasing
owned children and freeing storage exactly once. Alignment and variable
allocation sizes must be checked separately.

Strings and arrays occupied one word pointing at a header, length, capacity,
and trailing storage. Null represented empty. Strings retained a trailing
zero for compatible C calls. Arrays destroyed initialized elements only.
Grow unique buffers by moving their elements. Copy shared buffers with
element retains. Consider a 16-byte small-string representation later.

## 27, 30, 44–45, 63–64 · Workers and waiting

**Proposal.** A task record stores bounds, guard, machine context,
runnable/running/parked/dead state, cancellation, lock count, and optional
collector state. A trampoline enters the task and returns control to the
scheduler on completion. Assembly saves the target ABI's preserved state.
Start with one worker per CPU as a benchmark configuration. Try local
queues, global injection, batch stealing, then polling when idle. Begin
with locked ring buffers before attempting a Chase–Lev deque. Check global
work periodically and reclaim idle stacks after bursts.

For networking use nonblocking sockets with epoll on Linux or kqueue on
macOS. Try I/O first. On would-block, publish a read or write waiter,
recheck cancellation, park, and retry on wake. The proposed edge-triggered
poller and cancellation path competed to change parked to runnable via
one compare-and-swap. Separate blocking disk operations, DNS, and foreign
calls from ordinary socket waits.

**Review.** A state change alone leaves windows for missed readiness and
concurrent execution before the old worker has stopped. Add a park handshake,
stable registration lifetimes, and stale-event protection. See
[scheduling and I/O](scheduler.md).

## 65–66 · Rust packages

**Direction.** Make selected Rust crates feel like Finch imports. Keep
the compiler and runtime in Rust.

**Proposal.** Declare wrappers in `finch.toml`. Have `finchc` invoke Cargo.
A `finch-bindgen` tool and `#[finch_export]` annotations describe concrete
types and functions, generate C ABI shims, and produce Finch `.meta`
summaries. Link a static library. Borrow immutable byte or UTF-8 slices
for the duration of a call. Return opaque handles whose final release
runs the Rust destructor. Route calls through the stack bridge and mark
blocking functions explicitly.

First candidates included regex, compression, parsers, and synchronous
embedded databases. Arbitrary Rust generics, macros, borrowed results,
direct `.rlib` imports, and automatic Tokio integration were outside scope.
Prefer native Finch networking. The [interop chapter](interop.md) specifies
the smaller first experiment.

## 53, 60–61 · Original milestones and examples

1. Single-threaded compiler, naive ARC, CoW, and JSON parsed into an enum.
   Check memory behavior with sanitizers and leak accounting.
2. Traits, generics, erased values, and separate packages. Measure
   incremental builds against the sub-second aspiration.
3. M:N scheduling, structured tasks, sockets, then movable stacks. The
   stretch workload was an echo server with 50,000 simultaneous tasks.
4. Region checking, shared counts, cycle analysis, and local collection.
   Stress transfers and cycles under race and memory instrumentation.
5. Optimize ARC, share compatible specializations, consider small strings
   and LLVM. Defer io_uring, automatic blocking-call detection, and a custom
   allocator.

The examples to preserve as tests were JSON serialization via conditional
conformance, dashboard fan-out, a mutable request buffer sent through a
channel, a metrics snapshot outside a mutex, a slow-database HTTP service,
and a wrapped Rust regex. The revised plan moves safety checks ahead of
exposing concurrency and tests a much smaller executable before JSON.
