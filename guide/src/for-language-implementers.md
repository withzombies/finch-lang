# Finch for language implementers

Finch compiles ahead of time to native code. A task owns a stack and
exclusive access to parts of a **shared address space**. That choice
connects much of the language design. It lets Finch transfer a mutable
object graph without copying it, keep a pointer into a suspended frame
valid, and poll a Rust future that borrows from its caller.

## What does a function signature tell you?

Finch has nominal types, explicit function signatures and local inference.
A name and its ordered argument labels select a declaration. Argument
types alone cannot distinguish overloads. Generic calls
[specialize at concrete types](https://github.com/withzombies/finch-lang/blob/main/crates/finch-mir/src/lower_hir/monomorphize.rs).
Type erasure is explicit. For `any A & B`, the compiler builds
[one witness table](https://github.com/withzombies/finch-lang/blob/main/crates/finch-mir/src/lower_hir/witness.rs)
for both traits. A common ancestor contributes its slots once.

An ordinary call may suspend. The compiler also infers facts that have
no spelling in the signature. For a callback it tracks whether the callee
can retain it, how often it can invoke it and whether another task can
run it. The analysis follows forwarding calls. In `onExit` and `Drop`,
[a transitive check](https://github.com/withzombies/finch-lang/blob/main/crates/finch-sema/src/exit_check.rs)
requires bounded, infallible work and rejects suspension, blocking,
spawning and calls with unknown effects.

## How does heap isolation work?

Assignment copies a struct, including any references it contains.
Copying an array shares its buffer until mutation. Two arrays can have
distinct buffers and still point at the same mutable object. The
isolation check therefore follows **stored values**, including enum
payloads and instantiated generic fields.

Finch exposes one inferred sharing predicate, [`Send`](isolation-and-sending.md).
There is no second Finch `Sync` bound. The
[compiler computes a greatest fixed point](https://github.com/withzombies/finch-lang/blob/main/crates/finch-sema/src/isolation.rs).
It starts with candidates, rules out unsafe storage and propagates
failures through dependent types. A generic parameter contributes a
condition when the type actually stores it.

| What a class or actor stores | Can two tasks use the same instance? |
| --- | --- |
| `class` with `var seats: Int` | No. Even a reader could race a writer. |
| `class` with `let seats: Mutex<Int>` | Yes. Calls may overlap outside the critical section. |
| `actor` with `var seats: Int` | Yes. The actor handle stops the structural walk. A turn serializes the entire method, including its waits. |

**Transfer is a separate question.** A private, transferable class can
cross a task boundary via `move`. [Ownership analysis](https://github.com/withzombies/finch-lang/blob/main/crates/finch-sema/src/ownership.rs)
maps bindings to sets of possible origins, unions them at control-flow
joins and invalidates sender aliases that overlap a transferred identity.
Even after the join those names stay invalid. A child can return the
object into a fresh binding. If a helper hands its parameter to a child,
the caller's obligation propagates through forwarding functions to a
fixed point and survives in [module metadata](modules-and-workspaces.md#ownership-across-module-boundaries).

## What does sharing cost?

The [ARC count](https://github.com/withzombies/finch-lang/blob/main/crates/finch-rt/src/arc/header.rs)
encodes ownership mode. Positive counts are local, negative counts
are shared and zero is dead. Ordinary local retains and releases use
relaxed loads and stores. Concurrent updates use atomic read-modify-write
operations. Those operations protect lifetime alone.

Before publication the [MIR handoff pass](https://github.com/withzombies/finch-lang/blob/main/crates/finch-mir/src/passes/handoff.rs)
retires redundant sender aliases and flushes cycle candidates when
required. A shared copy promotes the reachable local graph. An exclusive
move can keep private nodes local and promote only shareable descendants.
Actor handles start shared. At an exclusive mutation site a unique
copy-on-write buffer can revert to local counting. Its children retain
their own modes.

## How can reference counting reclaim cycles?

The compiler finds strongly connected components in the **type graph**
of strong storage edges. A `weak var` contributes no edge. Finch tracks
whether a type can participate in a cycle and whether it can reach one.
For example, a list owner can reach a circular list without being a
member of it. A class implementing `Drop` must be proven unable to reach
a strong cycle.

At runtime the question concerns **particular allocations**. A nonfinal
release of a potentially cyclic local object makes it a candidate for
[Bacon–Rajan trial deletion](https://github.com/withzombies/finch-lang/blob/main/crates/finch-rt/src/arc/cycles.rs).
Consider two objects, `A → B → A`.

| Strong owners | Actual counts (A, B) | After subtracting internal edges in scratch space |
| --- | --- | --- |
| The cycle alone | (1, 1) | (0, 0). Both can be reclaimed. |
| One extra reference to A | (2, 1) | (1, 0). A keeps B alive too. |

The collector follows edges from every positive residual count.
It invalidates weak references to the entire dead set before freeing
any member. Outgoing releases run after the sweep so user cleanup
cannot run inside it. Local tracing stops at shared objects.

A [separate collector](https://github.com/withzombies/finch-lang/blob/main/crates/finch-rt/src/arc/actors.rs)
examines idle actor groups, including intermediate collections and
closures. Active turns bound the search. Before committing to retirement
it rechecks counts while excluding concurrent retains and weak upgrades.

## How do failure and cancellation reach native code?

The compiler lowers typed HIR into control-flow MIR, making moves,
reference counts, cleanup and cancellation edges explicit. A
[dataflow verifier](https://github.com/withzombies/finch-lang/blob/main/crates/finch-mir/src/verify.rs)
checks invariants before Cranelift emits native objects. For instance,
after a permit is granted, MIR must arm its release before the next
cancellation check.

The [calling convention](https://github.com/withzombies/finch-lang/blob/main/crates/finch-abi/src/status.rs)
separates the result payload from a status byte for normal completion (0),
propagated error (1) or cancellation (2). Returning `.err(e)` as data is a
normal completion. In `par let x = fetch()?` the **child** tests that
result. Failure can wake the parent and request sibling cancellation even
if the parent never reads `x`. Reading a binding joins the child. Scope
exit drains any remaining children.

## What moves between workers?

[Workers steal unstarted tasks](https://github.com/withzombies/finch-lang/blob/main/crates/finch-rt/src/sched/worker.rs).
After first dispatch a task stays pinned to its worker. A parked task
keeps its stack while another task runs. Poll points cooperate with
fairness and cancellation. A reactor handles I/O and timers through
kqueue on macOS or io_uring with an epoll fallback on Linux.

A running actor keeps its turn across suspension. Its mailbox holds up
to 64 waiting requests. Further callers wait for admission. Both queues
serve the oldest live waiter first. The [wait graph](https://github.com/withzombies/finch-lang/blob/main/crates/finch-rt/src/sync/actor/waits.rs)
tracks mandatory dependencies between tasks. A proven cycle traps and
reports call sites. An independent timeout can break a dependency.
These edges describe who needs progress from whom, separately from
which objects keep each other alive.

## How do stacks grow, and which tail calls disappear?

A task starts with 64 KiB of usable stack plus a guard page. The backend
[measures frames after register allocation](https://github.com/withzombies/finch-lang/blob/main/crates/finch-codegen/src/lower/stack.rs),
including spills and saved registers. A check can cover a bounded chain
of calls. If the call needs more space, Finch links a new guarded
segment and returns to the old segment when the call completes.

Earlier frames stay at stable addresses. That preserves caller-owned
argument and result slots. [Escape analysis](https://github.com/withzombies/finch-lang/blob/main/crates/finch-codegen/src/lower/captures.rs)
can also keep a mutable scalar capture and its nonescaping closure
environment in the caller's frame. A worker caches up to two empty 128 KiB
[segments](https://github.com/withzombies/finch-lang/blob/main/crates/finch-rt/src/sched/segments.rs)
so repeated crossings can reuse memory. Each crossing still switches stacks.

[Tail-call elimination](https://github.com/withzombies/finch-lang/blob/main/crates/finch-mir/src/lower_hir/tail.rs)
recognizes direct self recursion in nongeneric free functions with
scalar arguments and a restricted prefix of tests and arithmetic.
The compiler computes the new arguments before rebinding parameters.
For a [recursive `par let` whose result is immediately returned](green-threads.md#recursive-calls-and-task-count),
the parent still spawns and joins one child. The child runs the remaining
iterations as a loop with cancellation checks. Mutual recursion, pending
cleanup and outstanding siblings fall outside this optimization.

## Who polls a Rust future?

The generated wrapper pins the future once. The [Finch runtime](https://github.com/withzombies/finch-lang/blob/main/crates/finch-rt/src/ffi/future.rs)
drives it on the calling task's worker. A future can borrow the caller's
arguments or retain an `Rc` across `.await`.

1. Before each poll, Finch registers a wait. The [Rust `Waker`](https://github.com/withzombies/finch-lang/blob/main/crates/finch-bindgen/src/future_poll.rs)
   carries a callback, task ID and wait generation. A wake inside `poll`
   is remembered. A late wake cannot complete a later wait.
2. Rust polls on the worker's native stack. On `Pending` the call
   returns to the green stack before parking. The worker can reuse its
   native stack while the future stays pinned.
3. A wake schedules another poll. `Ready` delivers the result. Cancellation
   drops the pending future on the owner while its borrows are still valid.

[`finch-runtime`](rust-runtime.md) gives adapters Finch timers and a
bounded blocking pool. A blocking `poll` still ties up the worker.
[Tokio-dependent imports](rust-futures.md#where-should-a-slow-operation-run)
can opt into Tokio's drivers while Finch continues polling the future.
For a Rust **handle** exposed via `send_types`, bindgen checks Rust
`Send + Sync`. Selecting mutable or consuming methods can still restrict
the handle to [exclusive transfer](rust-values.md).
