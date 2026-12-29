# Verifying Finch with Kani, Miri and native assembly checks

## How to read a Kani result

A green job means that the assertions held for the executions admitted
by its harnesses. To judge a result, pick a failure the harness should
catch and trace it from input to observable effect.

1. **Find the operation.** A `// KANI:` tag names a
   [scheduled proof](../crates/finch-rt/tests/unsafe_kani_coverage.rs).
   Read the call and any stubs. For example, the
   [worker proof](../crates/finch-rt/src/kani_proofs/sched.rs) puts opaque
   task IDs through the [real queue operations](../crates/finch-rt/src/sched/worker/queues.rs).
   It checks where work goes and when the pending count drops. It models
   operations under a lock. The [native scheduler tests](../crates/finch-rt/tests/sched_and_io.rs)
   exercise competing workers.
2. **Check the domain.** Read the input types, assumptions and loop
   bounds. Ask which branches have a witness. In a disposable copy we
   restricted a descriptor slot to generation 1. Kani reported success
   with only **one of four** cover goals reached. This excluded the
   case where reusing a slot could revive a stale event. The
   [result checker](../scripts/kani_results.py) rejects that run. The
   [slot table](../crates/finch-rt/src/sched/poller_kqueue.rs) now retires
   an exhausted slot and keeps the all-ones generation reserved.
3. **Challenge the assertion.** Change one operation in a disposable
   copy, run the same proof and check *why* it fails. Our first timeout
   test reached all six of its goals yet missed a double release when a
   closure entered and returned an error. The
   [revised proof](../crates/finch-rt/src/kani_proofs/scope_and_sync.rs)
   drives the production trampoline, checks the remaining strong count
   and requires that seventh case. It detects the extra release. Restore
   the operation and check that the proof passes again.

Run the groups independently to inspect the results.

```sh
./scripts/verify-kani.sh runtime
./scripts/verify-kani.sh scheduler
./scripts/verify-kani.sh compiler
```

Each run starts with an empty Cargo build directory and deletes it on exit.
We reproduced a case where two source archives shared a build directory.
Cargo reused a Rust callback proof from the older archive because the
replacement files had earlier modification times. Both solver runs passed.
The cover check rejected the cached result because all nine witnesses
were missing. A clean build reached all nine. This matters even for
proofs without cover goals.

Each group checks the harness names, solver results and cover totals.
Review unreachable checks in the detailed output when changing a proof.
An unreachable allocation failure inside a bounded fixture and an
unreachable assertion in Finch deserve different conclusions.
[Kani's coverage guide](https://model-checking.github.io/kani-verifier-blog/2023/01/30/reachability-and-sanity-checking-with-kani-cover.html)
explains the distinction between a witness and a universal claim.

The `kani-check` feature runs concrete examples, including supplementary
models outside these groups. Miri checks executed Rust operations under
two aliasing models. Neither establishes that every thread schedule,
kernel event or program compiled by Finch is correct. The historical
coverage percentages below count annotations in an earlier checkout.

## Which side of a call did we check?

Suppose the compiler hands a string to a Rust adapter. The adapter wants
to keep it. A pointer tells us where the string lives. It leaves an
important question unanswered. **Who will release the string?**

[`Claim::take`](../crates/finch-rt/src/arc/obj_claim.rs) accepts an existing
strong reference. `Claim::retain` borrows one and acquires a second.
Dropping either guard releases one reference. `into_raw` transfers that
responsibility to the next owner. Ordinary Rust code can now use a guard
through early returns and cancellation. The unsafe step is choosing the
right constructor when the raw pointer arrives.

Three different checks help here.

1. **Check the caller.** The `requires` condition on `rt_rc_inc` accepts
   null or a readable header with a live strong count. A harness that
   reaches the call must establish that condition. Try `claim-zero-before-retain`
   below. It clears the count in the caller just before the retain. Kani
   must reject the call at the precondition. A live count alone cannot
   prove that a caller has a reference it is entitled to give away.
   The [handoff proof](../crates/finch-rt/src/kani_proofs/claims.rs) also
   tracks each claim and rejects a final release while the caller
   still holds its own reference.
2. **Check the implementation.** A `proof_for_contract` harness assumes
   the function's stated preconditions at entry and checks what it
   promises on return. For example, the [actor collector](../crates/finch-rt/src/arc/actors.rs)
   decides whether all remaining references come from the group itself.
   With three incoming edges and one temporary pin, a count of four
   balances. Five means a client may still be using the object. The
   [proof](../crates/finch-rt/src/kani_proofs/actor_edges.rs) subtracts the
   pin using checked arithmetic. The implementation adds it. They must
   agree even at the count limit and for both encodings of the count.
3. **Check the effect.** For [`write_array_result`](../crates/finch-rt/src/stream/pipe.rs),
   `modifies` names the output slot the operation may write. The postcondition
   checks the pointer and return status together. An empty success and a
   cancellation can both store null. Only the status distinguishes them.

```sh
python3 -I scripts/kani_mutations.py --case claim-zero-before-retain
python3 -I scripts/kani_mutations.py --case ffi-discard-active-output
```

The second experiment passes a null destination for a present value
in a generated Rust adapter. It checks that the output helper's
writability requirement fires at the caller.

### What the build enforces

The [contract audit](../scripts/kani_contracts.py) reads Kani's compiled
metadata. Each `DIRECT` entry must name the expected function, run as a
contract proof, and have a required cover goal and a checked result.
A `CALLER_CHECKS` entry records a function with a boundary condition.
The audit checks that Kani compiled its contract. To establish that a
specific caller enforces it, exercise that call in a proof and check a
failure like the two above. A caller the harness never visits contributes
no evidence.

An implementation proof can also support a larger proof. The
[interpreter](../crates/finch-interp/src/heap/budget.rs) checks the size
of a proposed allocation using wider arithmetic in the specification.
Its reservation proof uses `stub_verified` to rely on that checked
contract when reasoning about the rest of the heap budget. See
[Kani's function contracts](https://model-checking.github.io/kani/reference/experimental/contracts.html)
for the distinction between checking an implementation and using its
guarantees at a call.

### What the task contracts cover

The scheduler keeps small decisions in functions with contracts. The
admission contract also decides whether a final `scope.spawn` is held back.


| Decision | What the contract promises |
| --- | --- |
| Grow a stack | The new total is exact and never passes the limit |
| Choose a segment size | It fits the request and its reserve, or refuses |
| Admit a sibling | Inline only when the parent would wait, with no mask, cancellation or pool limit. A limited pool decides separately |
| First dispatch | An empty stack slot is filled once and a filled one is left alone |
| Claim a child | One runner at most, and a cancelled child is never entered |
| Count nested tasks | The count never wraps, and the warning starts at the exact level and only if none was printed |

`proof_child_has_one_runner` uses the checked claim contract through
`stub_verified` while it tries the claim, start and cancel orders.

These proofs treat each locked step as one action. They do not model two
threads racing for the lock, a context switch or generated code calling
the child. Miri and the native tests in
[`recursive_tasks.rs`](../crates/finchc/tests/recursive_tasks.rs) exercise
those parts, which is testing and not proof.

### When a failure is in the verifier model

On macOS with Kani 0.68 a retain appeared to change the capacity of a
new, empty Rust vector. The generated verifier program loaded the
vector's zero capacity from the address of the actor collector's
initially zero retain counter. The first retain changed the modeled
capacity to one. Later allocation and teardown errors were consequences
of that first bad value.

The two collector gates now live together. The [regression
check](../crates/finch-rt/src/kani_proofs/actor_edges.rs) constructs an
empty vector while a retain is active and asserts zero capacity before
checking actor retirement. Both operations still use the production
storage. Inspect the first invalid state when native execution and a
solver trace disagree. A clean native run alone cannot rule out a bug.

## Does the proof enter the operation?

Follow one dictionary lookup. A test that passes a null dictionary can
exercise the guard at the start of the function without ever comparing
keys. A second test might visit the comparison with two equal keys.
Both runs could miss a comparator that ignores the top bit. The
[dictionary proofs](../crates/finch-rt/src/kani_proofs/dictionary.rs)
include the case where that bit decides equality.

Start with the exact source file.

```sh
python3 -I scripts/kani_reach.py --file crates/finch-rt/src/collections/dict.rs
python3 -I scripts/kani_mutations.py --case dict-truncate-byte-key
```

The [source audit](../crates/finch-rt/tests/unsafe_kani_coverage.rs)
parses Rust source in workspace crates and build scripts. Each unsafe
operation needs its own safety explanation and a named proof scheduled
in the same crate. An outer function's annotation cannot cover an unsafe
block inside it. This mapping also applies to representative generated
Rust adapters. The compiler job checks the emitted standalone and Tokio
variants and executes the standalone fixture in Rust and Kani.
A successful standalone proof says nothing about an external executor
running callbacks on another thread.

The same audit lists every function marked as a Kani proof in every
crate, and [the gate](../scripts/verify-kani.sh) runs them all. No list is
kept by hand, so a new harness cannot be left out. A function named
`proof_` must carry the mark, and each proof must end within the time
limit of the gate, `FINCH_KANI_HARNESS_TIMEOUT`. A loop needs a
`kani::unwind` bound if Kani cannot find one. A bound that is too small
fails the proof. It never hides a path.

A check that Kani cannot finish is not a proof and has no mark. It is a
function named `smoke_` that the tests of its crate call with sampled
inputs. On 26 December 2026 the gate ran 492 of 870 marked functions.
Of the other 378, 153 proved, 28 of them only after they got a loop
bound, and 225 became `smoke_` tests: most run text through the real
lexer, parser or formatter, 42 need a random seed for a hash map, 4 make
a mutex of the system, and 6 reach `std::sync::Once`, where Kani 0.68
stops with an internal error. To make one a proof again, give it a small
model that Kani can finish, and mark it. The check of the suspect list
shows how: three candidates are more than the list holds under Kani, so
`proof_cycle_real_suspect_list_swap_remove_bijection` proves the removal
with two real headers, and the version with three stays a `smoke_` test.

The [entry audit](../scripts/kani_reach.py) puts a unique cover goal at
each unsafe body in a **temporary copy** and runs the assigned harnesses.
Open `reach.tsv` in the printed results directory. Read `assigned` beside
`entered_by` to see which other proofs happened to pass through the same
code. An unrelated witness cannot satisfy an assignment.

| Result | Interpretation |
| --- | --- |
| `reached` | At least one named proof reached the opening of the body. Check which branch, assertion and observable effect it exercises. |
| `unreached` | A named proof contained the marker but could not reach it. Check inputs, assumptions and early exits. |
| `not emitted` | No assigned proof reported the marker. Inspect the call path, target configuration and stubs. |
| `declaration` | There is no executable body to instrument, for example an unsafe trait implementation. Review its obligations at points of use. |

Run `python3 -I scripts/kani_reach.py --required` to reproduce the
compiler job's entry check. It selects all production sites outside
`finch-rt`, every ARC module, the shared buffer, array, dictionary, set and string
kernels, buffer pins, FFI buffer helpers and the stream pipe. A missing entry
fails that job. With no options the audit reports the whole source
inventory, including subsystems with known gaps. Generated programs
are checked separately.

The distinction mattered in Finch. The old dictionary mapping named
one proof for 118 operations. Only 33 of its entry markers were reached.
With separate key, allocation, lookup, ownership, iteration and destruction
proofs, the audit observed all 118. We also tried 16 implementation faults
including discarding a displaced value without releasing its claim.
The unchanged controls passed, and each faulty program broke its expected
assertion. Those numbers describe this experiment. They do not measure all
possible dictionary states or every instruction inside a block.

## Would these proofs catch a mistake?

Suppose we accidentally change the compiler so that a weak field keeps its
target alive. A proof could build a graph with the weak edges already
removed and check its cycle detector. That proof would still pass. We tried
this change and the old proof did pass. The revised proof starts with the
field declarations and calls the same filter as the compiler. Removing the
filter now fails the assertion that a weak back edge must let go of its
target. A second mutation checks the opposite mistake, dropping a strong
edge just because the field can change.

Try the experiment in a checkout with Kani installed.

```sh
python3 -I scripts/kani_mutations.py --list
python3 -I scripts/kani_mutations.py --case weak-back-edge-retained
python3 -I scripts/kani_mutations.py
```

The [catalog](../scripts/kani_mutations.json) pairs each edit to production
code with one proof and the exact failure it must produce. A separate
[required list](../scripts/kani_mutations.required.json) preserves the
faults assigned to each proof. Removing a case there is a change to the
release criteria. A duplicate edit under a new name fails validation.
The [runner](../scripts/kani_mutations.py) copies the source into a temporary
directory and uses a separate build directory. It checks the clean proofs
for a crate, makes one change at a time and then verifies the restored
source. The working tree stays untouched. The clean checks must reach
their cover goals both times. After restoration, the harness names and
aggregate counts of checks, unreachable checks and cover goals must
match the baseline. Kani's terse output does not list every successful
assertion.

| Result | What to inspect |
| --- | --- |
| `caught` | The intended assertion failed. A change can also break other assertions explicitly listed under `related` in the catalog. Any additional failure makes the result inconclusive. |
| `survived` | Kani accepted the changed implementation. Check whether the change affects the contract, whether the input can reach it and whether the assertion observes it. |
| `inconclusive` | A build, timeout, unwinding check, unexpected failure or incomplete result prevented a verdict. Resolve the cause before counting the case. |

The command fails unless every change is caught and all the clean checks
pass. It prints a directory under `target/`. Pass `--output` to choose a
new directory. Read `results.json` alongside each named log. The final
`summary.json` is written only after the restored proofs pass. The Linux
x64 toolchain workflow runs the catalog in three jobs with `--part 1/3` to
`--part 3/3` and keeps the files of each in a `kani-mutations-N` artifact.

### Checking the saved evidence

Use the same checkout and the same `--part` as the run. If you downloaded an artifact, unpack
it so that `results.json` and `summary.json` sit in the directory you
pass to `--replay`.

```sh
python3 -I scripts/kani_mutations.py --output target/proof-review
python3 -I scripts/kani_mutations.py --replay target/proof-review
```

Replay reads the logs without starting Kani. It requires every selected
fault exactly once, rechecks the failed assertions and verifies the
clean results on both sides. Two changes can trip the same assertion.
For example, returning a read buffer too early and reporting an I/O error
as a success can both lead to the same unexpected completion. Replay
compares each log to the SHA-256 recorded for that filename, so swapping
their logs fails the check. Each log identifies the host, Kani and CBMC
versions, invocation and, in CI, revision. Replay also checks the gate
scripts, required list, catalog, original and modified source files, and
a digest of the build inputs including the proof code. For a partial run, repeat the same `--case` options.
A partial directory cannot stand in for a complete run.

These checks catch stale or incomplete evidence. A person who can edit
the logs and the report can also change the recorded digests. Use the
artifact of a trusted build or repeat the experiment.

For a new regression, first reproduce the observable failure in a native
test. Find the smallest operation that decides it and add an independent
assertion with a witness for that path. Restore the bad operation in the
catalog. Keep the proof and its inputs unchanged during the experiment.
For example, the integer tests calculate the limits independently from
Finch's declared widths, and the cursor test places an escape **after** an
ordinary argument. Reusing the compiler's own width calculation or testing
only the first argument would miss those mistakes.

### A timeout during constructor rollback

When a constructor fails, the caller cleans up the fields it initialized.
The runtime must then release the storage exactly once. Calling the field
destructor again could release the same object twice. Running `Drop` could
let user code read an unfinished object.

The [rollback proof](../crates/finch-rt/src/kani_proofs/allocation.rs)
uses a class and an actor whose callbacks record each invocation. Injecting
the extra field cleanup initially timed out. The solver followed other
callbacks with the same signature into recursive collection destruction.
Neither descriptor in this proof can select those callbacks.

The proof now [fails immediately](../crates/finch-rt/src/kani_proofs/allocation/boundary.rs)
if it enters an array, dictionary or set destructor. It keeps both fixture
callbacks and the real deallocator. Try `--case arc-rollback-repeats-fields`
and `--case arc-rollback-calls-drop`. Each must fail the assertion about
the recorded calls. Hitting a collection guard instead makes the result
inconclusive.

### The last enum case is empty

A Finch array has one stride for all its elements. Imagine an enum whose
first case carries a record and a string, and whose last case carries
nothing. If the last case decides the stride, the second element can
overwrite the first. Try `--case enum-last-variant-wins`.

The [layout proofs](../crates/finch-codegen/src/kani_proofs.rs) call the
[packing code](../crates/finch-codegen/src/layout/packing.rs) used for
records and tagged enums. They check the gap before each field, its
alignment and the final stride. For the enum, the largest case and the
case requiring the strictest alignment can be different. The proof
varies three field sizes through the range of `u32` and each alignment
from 1 through 16 in powers of two. A separate proof checks that a call
can carry either a large success or a large error after its header.

The solver checks the layout calculations. Native tests construct MIR
types and check the cache, calling conventions and generated objects.
[An executable Finch example](../stress/record_layout.finch) reads the
neighboring array elements and crosses task boundaries in both directions.

### A pending Rust future loses its waiter

A pending future may save a waker and get polled again with another one.
The [Rust runtime proofs](../crates/finch-runtime/src/kani_proofs.rs)
check five operations in sequence under the reply lock. A poll on an
open reply registers the latest waiter or receives a ready value.
Completion can wake the latest waiter once. Cancellation closes the reply.
A later poll cannot reopen it.

The [generated adapter proofs](../crates/finch-bindgen/src/kani_proofs.rs)
drive up to two visits to the Rust future. They also test the exact
numeric checks embedded in generated buffer adapters. Earlier checks
accepted a change that skipped releasing a zero-length buffer with
nonzero capacity. An empty buffer with spare capacity still owns an
allocation. Try `--case ffi-skip-empty-allocation`.

These tests assume the foreign caller provides live storage with the
specified ownership. A valid length alone cannot establish that fact.
Native and Miri tests exercise real buffers and callbacks. These bounded
traces leave concurrent thread schedules outside the proof.

### A child returns a zero word

The [child result proof](../crates/finch-rt/src/kani_proofs/scope_and_sync.rs)
checks the [production ownership transitions](../crates/finch-rt/src/scope/owned_par.rs).
If admission fails, the argument pack needs its abandonment callback.
Once a child takes the pack, running that callback would release the same
arguments twice. A successful result likewise has one owner. The parent
can take it through a join or leave it for scope cleanup. A zero word is
a valid result and still needs the registered destructor if unread.

A child may publish an error and then observe cancellation. Which outcome
does the parent receive? The error has priority. The ordinary result and
the error have separate cleanup callbacks. The proof counts each and
checks the parent gets the right value even when both events occur.
Try `--case result-swallow-error` to see the failure, or
`--case result-spurious-discard` to test ownership after a successful join.

A clean run measures the listed mistakes. It gives no percentage for
unexamined code. The permit proof checks updates under a lock. The string
and ARC leaf proofs check allocation, ownership and destruction without
the operating system's thread-local destructor registration. Native
tests and Miri still have to exercise that integration.

### Which mistakes escaped the first checks?

Try one case at a time with `--case`. These names are stable even when
the code moves. Each example changes one implementation decision.

| Injected change | Why the earlier proof missed it | What the check now observes |
| --- | --- | --- |
| `array-remove-retains-missing` | After a missed removal, cleanup reset the owner count before checking it. | The [removal proof](../crates/finch-rt/src/kani_proofs/array/edit.rs) checks that both owners remain when it retires the snapshot. |
| `array-pop-shrinks-capacity`, `array-slice-keeps-source-capacity` | The elements and lengths were correct even with the wrong capacities. | The [array proofs](../crates/finch-rt/src/kani_proofs/array.rs) check that an in-place pop preserves capacity and a copied range has exactly the requested capacity. |
| `table-remove-other-key`, `table-replace-keeps-old-value` | Removing the wrong key or putting the old value back gave the expected length and claim counts. | After counting retains and releases, the [table proof](../crates/finch-rt/src/kani_proofs/table.rs) looks up the edited key in the original storage. With one owner it checks the new value or absence. With two owners it checks the snapshot. |
| `worker-toggle-permit` | The permit bit always started opposite the requested value. A toggle looked like a store. | The old and requested values vary independently. Repeating the same assignment preserves the worker's current task. |
| `wire-read-swap` | Checking that a slice had eight bytes said nothing about their significance. | The [word proof](../crates/finch-rt/src/kani_proofs/batteries_crypto_regex.rs) reconstructs the number with shifts and checks the encoded bytes independently. |
| `wire-write-inserts` | The length check covered reads. A writer could keep the entire old word as well as the new one. | The prefix, new word and remaining suffix must cover exactly the original length. |
| `abi-misroute-linux-x64` | Enumerating the targets did not exercise the table that maps CPU and OS names to a target. | The [ABI proof](../crates/finch-abi/src/kani_proofs.rs) runs both normalized spellings through the production lookup. Native tests include parsing, case folding and trimming. |
| `mir-cyclic-owner-not-drained` | The transferred buffer can be acyclic even when its old owner was part of a cycle. | The compiler has to inspect retired owners before deciding whether to flush collector candidates. |

For the word cases, byte order and width vary over frames of zero to
ten bytes, and the offset spans the entire signed 64-bit domain. The
[typed operations](../crates/finch-rt/src/batteries/endian_rt.rs)
choose byte ranges and build the three slices before allocation.
Native and Miri tests take the additional step through the ABI output
pointer, allocation and release. A read followed by a write of the
same value would be a weaker test. Two reversed conversions can agree.

### Who checks the compiler's publication sequence?

Suppose a private owner links back to itself and also contains a string.
The receiver needs the string. Releasing the owner's last external
reference can put it on the cycle collector's candidate list. If the
compiler only inspects the string, it can miss that pending work.

[Lowering](../crates/finch-mir/src/passes/handoff.rs) prepares outgoing
values, retires old aliases, clears conditional cleanup flags, drains
when necessary, then promotes the values that will be shared. Moving
a private object can require making its shareable fields visible while
leaving the object itself private. A copied shared reference requires
the whole value to be ready for sharing.

[Four bounded checks](../crates/finch-mir/src/kani_proofs/handoff.rs)
exercise the ordering decisions, promotion mode, sender state at a
control-flow join and the verifier's final group of promotions.
[Native tests](../crates/finch-mir/tests/handoff_barriers.rs) also build
full instructions and remove or reorder them. This last step matters
because an implementation can choose the right operation and still
emit it for the wrong field.

### What does a failed file submission own?

Two different users of `io_uring` have different obligations. The
[socket poller](../crates/finch-rt/src/sched/poller_io_uring.rs)
keeps a pending read alive after the task leaves. The
[file worker](../crates/finch-rt/src/sched/uring_fs.rs) borrows the
caller's storage on a private ring without submission polling.
An interrupted system call by itself does not tell the worker which
pointers it can release.

For a [read linked to a deadline](https://man7.org/linux/man-pages/man3/io_uring_prep_link_timeout.3.html),
the worker stages both requests together. After an error it checks
which entries the kernel took from the submission queue.

| Accepted entries | Required action before returning |
| --- | --- |
| Neither | Retry an interruption. On rejection discard the ring with its still-queued pointers before falling back. |
| Only the read | Keep the detached timer out of the kernel. Request [synchronous cancellation](https://man7.org/linux/man-pages/man3/io_uring_register_sync_cancel.3.html) if available and wait for the read's completion. |
| Both | Match both completions by their IDs, in either order, even when waiting reported an error. |

A cancellation request alone cannot release the buffer. If the timer
was never accepted and the read cannot be cancelled, draining the read
can exceed the requested deadline. The [file-worker proof](../crates/finch-rt/src/kani_proofs/uring.rs)
checks the decisions over bounded queue and completion observations.
The [driver tests](../crates/finch-rt/src/sched/file_completion.rs)
supply interruptions and short submissions deterministically. Native
tests exercise a real Linux ring and the fallback. The proof assumes
the kernel reports accepted requests accurately. It cannot guarantee
that a device will eventually finish.

## Linux x64 and the current checks

The [toolchain workflow](../.github/workflows/toolchains.yml) builds
on macOS arm64, Linux arm64 and Linux x64. Each job unpacks its archive
into a clean directory outside the checkout, checks the tools and links
native examples against the bundled runtime. The [package test](../scripts/test-finch-package.sh)
also hides the archive temporarily to check that missing runtime files
produce a diagnostic.

For context switches, the checks answer different questions.

* [The x64 byte decoder](../crates/finch-rt/src/sched/asm_verify_x64.rs)
  models the instructions used by Finch. [Five Kani harnesses](../crates/finch-rt/src/kani_proofs/sched_x64.rs)
  check context layout and startup, the switch round trip, aliasing the
  two context pointers, the task trampoline and the native call stack.
* [The ELF check](../scripts/verify-x64-asm.sh) compares symbol bodies in
  the compiled archive with the bytes used in the model. Its self-test
  checks that a changed object fails verification.
* [Native tests](../crates/finch-rt/src/sched/context_x64.rs) exercise
  actual switches, checking callee-saved registers, floating-point
  controls, stack alignment and callback results.
* [Miri](../scripts/verify-unsafe.sh) checks executed Rust paths under
  both Stacked Borrows and Tree Borrows. It cannot execute the assembly.
  Bounded proofs cover the inputs and assumptions in each harness.
  The native tests and disassembly check connect the model to the binary.

Run `./scripts/verify-unsafe.sh` for the local checks. The hosted Linux
x64 workflow separates native tests and Miri from three [Kani groups](../scripts/verify-kani.sh)
so the proof jobs have independent memory and time budgets. To reproduce
the x64 package checks with Docker, run [the x64 script](../scripts/test-linux-x64-docker.sh).
It builds with `--platform linux/amd64`, checks the release archive and
exercises it offline. The hosted x64 runner also tests on native hardware.

A machine of CI has 15 GB of memory, and GitHub stops a job that wants more
without naming the proof. Its log then ends with "The runner has received a
shutdown signal". The last `Checking harness` line above names the proof. Give
its loops the exact `kani::unwind` limit first, because one round more took 27 GB
instead of 6 in `proof_constant_publication`. If that is not enough, measure
`#[kani::solver(minisat)]`. It halved the memory of some proofs and made others
slower.

### Keeping a proof within the memory limit

The [SQLite statement proofs](../crates/finch-rt/src/kani_proofs/sqlite_rows.rs)
split the two writes by slot. Writing to `(0, 1)` grows the cache,
`(1, 0)` fills a gap, and `(0, 0)` and `(1, 1)` replace a statement.
Each proof tries both SQL texts at both slots. The [result checker](../scripts/kani_results.py)
requires all four lookups in each proof, after the checks for reset,
finalization and database close. Native tests and Miri run all 16 cases.

The [mutex proofs](../crates/finch-rt/src/kani_proofs/mutex_abi.rs)
give acquisition and cancellation separate calls through the same ABI.
Both check the returned status and all three locks. The suspect list
proof reserves room for its two headers before trying both removal orders.
The [collector](../crates/finch-rt/src/arc/cycles.rs) pops the last entry
and updates its existing index only if it fills a gap. This keeps the
duplicate registration and both removals in one proof. A four-entry test
compares the positions after each removal with `Vec::swap_remove`.

The [release proof](../crates/finch-rt/src/kani_proofs/retire.rs) has one
member. Its Kani stub checks that decoding the tagged pointer yields that
member's descriptor before returning the known address. The
[header proof](../crates/finch-abi/src/kani_proofs/headers.rs) checks
`ObjHeader::desc_ptr` itself with two different descriptors.

The [byte array fixture](../crates/finch-rt/src/kani_proofs/array/fixtures.rs)
can use local storage in Kani when the original array must survive the
call. This keeps the types of the element callbacks visible to the solver.
The fixture checks the alignment, offsets and exact allocation size.
Even one byte of trailing padding could hide a write past the last slot.
Buffers that can move and new results use the runtime allocator. Native
tests and Miri use it for the inputs too.

On macOS arm64, six array proofs took 87.7 seconds at `91bf56c1c` and
37.4 seconds at `d08120b6b`. These are sums of Kani verification times
averaged over two runs in opposite revision order. The largest solver
RSS sample fell from 5,576 to 970 MiB. The runs used Kani 0.68.0 and
CBMC 6.11.0 with the 8 GiB limit and one solver at a time. The removal
proof uses MiniSat. All 17 required witnesses passed, up from 14.

To measure those six proofs and the dictionary edit on the current tree,
run the [measurement script](../scripts/kani_measure.py).

```sh
python3 -I scripts/kani_measure.py \
  proof_array_append_alias proof_array_insert_copy proof_array_remove_claims \
  proof_array_pop_transfer proof_array_set_snapshot proof_array_slice_claims \
  proof_table_edit_claims
```

Each run builds a fresh copy, resolves full paths or unique names from the
runtime proof inventory and checks that each selected proof ran once and
reached its required cover goals. The default memory limit is 8 GiB and
each proof has ten minutes. The script saves the log and `measurements.tsv`
under `target/`. It samples solver RSS every half second. A blank peak
means no sample could be assigned to that proof. For the full runtime
group, run `FINCH_KANI_PEAKS=target/peaks.tsv ./scripts/verify-kani.sh runtime`.

### Cancellation during a join

The [coverage map](../stress/README.md#structured-concurrency-and-cancellation)
links the guarantees to small tests and their native stress workloads.

A parent can prepare a return value while a child is still running.
Cancelling the child must also stop ordinary execution in the parent
when the enclosing operation has been cancelled. Checking just the final
`.cancelled` result missed a bug here. The parent resumed for one more
statement after `withScope` drained its children.

The [native test](../crates/finchc/tests/structured_drain.rs) uses a child
that waits for the parent to prepare a reply, then cancels the operation.
It counts child cleanup, parent side effects and final releases of the
saved reply. The child must clean up once, the next statement must never
run and the reply must be released once. The test covers explicit and
implicit returns, an unread `par let` and a fallible return.

The scheduler verification group runs [the stream and task
harnesses](../crates/finch-rt/src/kani_proofs/tbb_engine.rs), including
the single-winner decision in `parRace`, the cancellation status passed
to compiled code and the upper bounds on workers for a pipeline.
These bounded checks cover individual decisions. The [runtime tests](../crates/finch-rt/tests/sync_and_scopes.rs)
exercise races between tasks, including an outer cancellation during
child cleanup.

### Cancellation before a child starts

Only a worker that already holds a slot can run a nested `par let`
inline in a full pool. A caller waiting for its first slot used to
receive the same answer when interrupted. It ran the child on its
own stack, outside the quota, then continued past the declaration.
The [native regression](../crates/finchc/tests/inline_par_let.rs) holds
the only slot in a separate request. A cancelled waiter and an expired
waiter must each release their ticket without entering the child.

The [queue test](../crates/finch-rt/src/scope/pool.rs) checks the priority
index while the slot is still busy. Removing 256 waiters previously left
256 entries in a second index until the holder finished. The pool now
removes the ticket on either cancellation or grant. The [trace workload](../stress/rust_callbacks/profile/src/slots.finch)
repeats this pattern with real green threads and then reuses the slot.

Cancellation can also arrive after the child has a slot but before it
starts. The child has no ownership record yet. Returning its reservation
must leave the parent's slot intact. Miri runs this case with a live pool.

Two [Kani checks](../crates/finch-rt/src/kani_proofs/tbb_engine.rs) cover
smaller questions. `proof_pool_slot_quota_and_sibling_decision` checks
the claim step, six symbolic quota operations and every combination of
the three inputs to the sibling decision. `proof_pool_handle_projection`
checks that a null or unrelated handle cannot give access to a pool.
Keeping the checks separate avoids applying the six-operation bound to
the handle check. Both run with loop unwinding assertions enabled.

### What stays allocated after a burst?

The [large cancellation case](../stress/cancellation_boundaries.finch)
starts 5,000 clients, each with a sleeping child. After cancellation,
every client waits again and checks its task-local value. In both Finch
build modes the checks passed, but the macOS exit scan reported three
288 KiB allocations. Counting the entries at shutdown showed that the
task registry, parent links and interruptible waits were empty. Their
tables still had space for over 10,000 entries apiece.

These tables serve all runtimes in the process. They reuse their storage
between bursts. Once the workers have stopped, shutdown locks one registry
at a time and releases the storage of empty tables. A [two-runtime
test](../crates/finch-rt/src/sched_bridge.rs) shuts down one runtime while
the other has a pending wait. Its live registration must still accept
the correct wake and reject a stale one. The [wait graph test](../crates/finch-rt/src/sync/actor/waits.rs)
also checks capacity directly. Repeat the [large leak scan](../stress/README.md#run-larger-inputs-and-check-for-leaks)
to exercise the complete program.

### Two cancellations on the same task

A scope can receive its own cancellation and one meant for an outer
scope before it resumes. While resolving the local result, the runtime
must look past its own signal. A second list of signals in the scheduler
bridge used to copy only the first target from `Runtime::cancel`. This
could hide the outer signal during cleanup.

The [scheduler bridge regression](../crates/finch-rt/src/sched_bridge.rs)
sends a local signal, an outer signal and a duplicate of the first while
the task masks cancellation. Ordinary waits respect the mask. The drain
still sees the outer signal. Retiring both leaves the next wait clean.
[`proof_nested_boundary_interrupt_precedence`](../crates/finch-rt/src/kani_proofs/sched.rs)
checks the production signal list with arbitrary IDs, duplicate delivery,
task cancellation and retirement. The [native stack test](../stress/recursive_stacks.finch)
checks the generated cleanup code with one token shared by all the
nested boundaries.

The `==` or `hash` of a key, and an update of a `tasks.Combinable`, holds back
only what comes from outside of it. One
function, [`acts`](../crates/finch-rt/src/sync/hold.rs), decides that for every
wait and poll. Its contract covers all signals, policies and marks, and
`proof_key_callbacks_restore_the_outer_mark` checks two nested callbacks. The
proofs do not cover the deadline, which a callback takes off the task and puts
back. A runtime test and [this program](../stress/key_callbacks.finch) do.

The search for deadlocks asks the same rule through `reaches`, whose contract
`proof_hold_reach_contract` checks against `acts`. `proof_held_wait_goes_on`
checks that a signal which is held back does not end a wait. The walk over
parents, children and limits is not proved. [Its tests](../crates/finchc/tests/deadlocks.rs)
run cycles with every task held, with some of them held and with an older child.

### A cancelled retry ran all 1,000 attempts

[The retry test](../stdlib/tasks/tasks_tests.finch) counts calls as well
as checking the final result. Cancelling the first attempt used to
produce `.err(.cancelled)` **after all 1,000 calls** when the delay was
zero. The compiler emitted a scheduler check at the end of each loop,
then discarded its cancellation status. The loop now takes the same
cleanup path as an interrupted wait. The test expects one attempt with
or without a delay.

The [MIR verifier](../crates/finch-mir/src/verify.rs) checks the
compiler's calls to `rt_poll_check`, `rt_yield_now` and `rt_sleep_ms`.
Each must have a path for cancellation that differs from the path for
normal return. The [negative tests](../crates/finch-mir/tests/verifier_negative.rs)
remove that path or redirect it to success. The verifier catches both
mistakes. We still run the program to check which tasks stop and which
cleanup actions run.

[The native test](../stress/cancellation_boundaries.finch) checks `while`,
`continue` and three kinds of `for` loop. The
[runtime profile](../stress/rust_callbacks/profile/src/structured.finch)
also puts a busy loop next to a failing `par let` sibling. The loop must
stop and run cleanup even when both tasks share one CPU.

### A cancelled filter kept searching for a match

An array predicate cancelled its token and returned `false`. A
four-element `firstIndex(where:)` still made four calls. A stream that
filtered out every value visited all 4,096 inputs. Checking only when
the consumer receives an item cannot stop a filter that never emits one.

The [compiler tests](../crates/finchc/tests/structured_drain.rs) check
that 14 searches, comparisons and formatting operations stop after one
callback each. They also cancel partway through four stream traversals.
All 16 objects must be released before the caller sees cancellation,
including objects in an unfinished batch.

The [stream runtime](../crates/finch-rt/src/stream/mod.rs) checks for
interruption between pulls and keeps the pending value until the
traversal's children finish. A pull can run Finch code, park and resume
on another worker. It must release the native lock before doing so.
[Kani](../crates/finch-rt/src/kani_proofs/tbb_engine.rs) checks which
operation owns cleanup when a close happens before, during or after a
pull. Miri runs a cursor that closes itself inside the callback.

The [native workload](../stress/rust_callbacks/profile/src/structured.finch)
includes a filter over `0..<Int.max`. A sibling waits for the predicate
to run, then fails through `?`. Both an inline filter and a buffered
producer must stop and let the original error reach the caller.

### Checking a loop without taking a lock every iteration

The worker borrows the running task to check for cancellation. If the
task yields, the worker checks again on return. A sibling can cancel it
while it is off the CPU. The [one-worker test](../crates/finch-rt/tests/sched_and_io.rs)
forces that ordering and checks the return value of the yielding poll.

The [parking state machine](../crates/finch-rt/src/sched/park.rs) publishes
one bit under its lock when adding or retiring signals. A clear bit lets
the loop continue without taking the lock. A set bit means the worker
must check the pending signals and the cleanup mask under the lock.

* [Kani](../crates/finch-rt/src/kani_proofs/sched.rs) checks the serialized
  updates for stale and current wakes, two scope IDs and an optional
  task cancellation. The harness varies whether cleanup is masked.
* The native and Miri tests use the real mutex, race two deliveries
  against retirement, and check that a stale wake cannot revive a
  request. These tests sample schedules. They cannot cover every
  interleaving.

### Asking a loop to stop with one word

Compiled code does not call the runtime in each round. It loads one
[word of its task](../crates/finch-rt/src/sched/requests.rs) and calls
`rt_poll_check` only if the word is not zero. A cancellation, a turn for
another task and a due pass of the cycle collector each have a bit. The
sender makes the reason visible and then sets the bit. The task clears the
bit and then looks for the reason. A request that arrives in between leaves
its bit for the next round.

* [Kani](../crates/finch-rt/src/kani_proofs/sched.rs) places each step of
  two senders before a poll, between its two halves or after it, in
  `proof_task_requests_are_never_lost`. A copy that looks before it clears
  loses a cancellation, and the proof reports it.
* That proof takes the steps in one order for all threads. A test races two
  senders against a task on real threads and also runs under Miri. It
  gives the reasons no order of their own, so only the word can carry them.
* A native test follows the word through each kind of request, also through a
  cancellation that a cleanup holds back.

### Cancelling a long deadline without a kernel call

An operation that beats a deadline can immediately discard the timer.
Registering and deleting one kernel timer for each short operation made
that common case expensive. The [timer queue](../crates/finch-rt/src/sched/timers.rs)
orders deadlines in memory for macOS `kqueue` and both Linux reactors,
`io_uring` and `epoll`.

The reactor publishes its next wake time under the same lock that adds
timers. An earlier insertion wakes it once. Cancelling the earliest
timer can cause a harmless early wake. Callbacks and destructors run
after unlocking so they can cancel another timer. The reactor checks
the full deadline again on return. On macOS even a 64-bit `timespec`
needs a limit of `i32::MAX` seconds per `kevent` wait.

The [trace workloads](../stress/rust_callbacks/profile/README.md)
gave these results on one macOS arm64 machine. DTrace counted entries
to `kevent` in the attached process. Elapsed times are medians of 21
separate untraced runs of each binary, alternating their order.

| Workload | Earlier calls | Queued calls | Earlier ms | Queued ms |
| --- | ---: | ---: | ---: | ---: |
| `timeouts` | 518 | 11 | 33.3 | 30.0 |
| `groupcancel` | 2,113 | 161 | 141.4 | 127.3 |
| `group` | 133 | 103 | 22.1 | 18.5 |

One isolated timer took four `kevent` calls instead of three. For
`group` the worker also waited more often on its condition variable
(110 calls to `__psynch_cvwait`, up from 14). The trace check allows
scheduler variation and checks counts independently of elapsed time.

[Kani](../crates/finch-rt/src/kani_proofs/sched.rs) checks the deadline
choice, wake decision and wait limits. Native tests insert an earlier
timer from another thread after the reactor publishes its wait and
check that only the live callback runs. They also exercise cancellation
from inside a callback and while dropping its captured values.

### When does a Linux timer start?

The task asks for 20 ms. The reactor is busy for 25 ms. With a relative
`io_uring` timeout submitted after that delay, the kernel would still
wait another 20 ms. Finch now records the deadline when the task asks.
It limits the next wait to the earliest deadline, then fires up to 64
callbacks between batches of I/O. A linked timeout on an individual
file operation stays attached to that operation.

The [Linux regression](../crates/finch-rt/src/sched/poller_io_uring/linux_impl/epoll_tests.rs)
holds back the first poll until all 130 timers are due, cancels one and
polls without blocking. The first poll previously delivered zero on the
ring. Both backends now deliver 64, 64, 1 and 0. A second test interrupts
a long wait by adding an earlier deadline. It also forces the path for
kernels without [`IORING_FEAT_EXT_ARG`](https://man7.org/linux/man-pages/man2/io_uring_setup.2.html).
That path [polls the ring descriptor](https://github.com/torvalds/linux/blob/v5.10/fs/io_uring.c#L7860-L7876)
after submission, so no timeout request holds a pointer to reused storage.
The test runs on a current kernel.

One Linux arm64 `strace -f -c` comparison of the [shared token workload](../stress/rust_callbacks/profile/src/structured.finch)
counted 492 `io_uring_enter` calls before the change and four after it.
The idle baseline was two in both runs. The test races four callers to
cancel 64 sleeping tasks and repeats four times. The [trace check](../scripts/profile-runtime.py)
leaves room for scheduling differences while rejecting a return to a
kernel call per retired timer.

The [seven Linux reactor harnesses](../crates/finch-rt/src/kani_proofs/uring.rs)
include the current five completion tags, the timeout rounding shared
by `poll` and `epoll_wait`, and the wake and rearm decisions. The earlier
seven-tag layout in the historical ledger included two timer tags.

### The second socket read could sleep forever

The TCP example sends `ping`, waits for a reply, then sends `hello finch`
and a newline. On Linux with the `epoll` fallback, the server could sleep
with all 12 bytes of that second message already waiting in its socket.

1. The poller took the first read request off its list. It planned to
   remove the socket from `epoll` and released the lock.
2. Before going to sleep, the worker retried the read. It got the first
   message and registered the next read. The socket still appeared to be
   registered, so the worker had no reason to ask Linux to watch it again.
3. The poller applied the earlier removal. Linux no longer knew to wake
   the second reader.

[The poller](../crates/finch-rt/src/sched/poller_io_uring.rs) now updates
the waiting tasks and the kernel registration under the same lock. It
releases the lock before waking a task, since the task can immediately
request another read.

[The Linux tests](../crates/finch-rt/src/sched/poller_io_uring/linux_impl/epoll_tests.rs)
force `epoll` even when `io_uring` is available. They exercise the late
wake, independent reader and writer, failed registration and reuse of a
descriptor. [Kani](../crates/finch-rt/src/kani_proofs/uring.rs) checks
which operation to request for each combination of old and new interests.
Miri exercises all 16 combinations. The Linux tests cover the actual
kernel calls.

```sh
cargo test --locked -p finch-rt --lib epoll_tests::
```

### Growing a small task stack

The [current stack design](../guide/src/green-threads.md#deep-inputs-and-the-call-stack)
supersedes the 1 MiB per-task workaround in finding 19 below. A task
starts with 64 KiB and a guard page. A call that needs more space links
a guarded segment. Its caller stays in place.

* [Code generation tests](../crates/finch-codegen/src/lower/stack/tests.rs)
  check which call chains fit one reservation, using the actual machine
  frames and call sites. Unknown and recursive calls keep a check.
* [Kani](../crates/finch-rt/src/kani_proofs/sched.rs) checks request
  arithmetic, available space, restoration of the active bounds and
  the two-slot pool. It models the handoff without executing assembly.
* [Native tests](../crates/finch-rt/src/sched/segments.rs) park nested
  calls on one worker, check caller addresses and count new mappings over
  10,000 repeated crossings. [Finch stress tests](../stress/recursive_stacks.finch)
  exercise linked calls, mixed arguments and cleanup on cancellation.
* The compiler cannot measure the frames inside linked Rust or C code.
  Test both runtime profiles. For example, hashing an 8 KiB input selects
  a routine with a frame larger than the entire initial task stack on an
  unoptimized arm64 build. [The regression](../stdlib/hash/hash_tests.finch)
  checks the results of both parallel calls on the worker's native stack.

## First verification campaign

> This report records the first verification campaign. Its counts describe
> that snapshot. The [current RFC checks](kani-regressions.md) cover the
> newer actor, ownership, scheduler, filesystem and library changes.
> Run the [verification script](../scripts/verify-unsafe.sh) for the
> current source tree.

Finch is a compiled native language with M:N green threads, deterministic bi-modal ARC, copy-on-write collections, structured concurrency, and direct C-ABI Rust interop. Building a runtime and compiler for a memory-safe language in Rust puts an unusual amount of trust in low-level code: tagged object headers, raw pointer arithmetic inside single-allocation hash tables, hand-written AArch64 context-switch assembly, lock-free parking state machines, FFI shims, and UTF-8/UTF-16 span math.

Passing unit tests and stress tests is not enough when one misaligned read, one `u32::MAX` edge case, or one pointer-provenance violation can silently corrupt memory or miscompile user code. This report documents the multi-layer verification stack we built across all **13 workspace crates**—combining **495 symbolic Kani harnesses** (including **94 direct CBMC 6.11.0 proofs** covering 100% of `finch-abi` and 100% of `finch-rt`'s `unsafe` code across core runtime, crypto/TLS/bignum/mem/regex/compress batteries, OS/system batteries, and Linux `io_uring`), **Miri under both Stacked Borrows and Tree Borrows**, a **4-layer AArch64 machine-code verifier (macOS arm64 Mach-O & Linux arm64 ELF)**, a **mechanical 100% `unsafe`-to-Kani coverage gate**, and **workspace-wide panic/unwrap Clippy bans**—and catalogs **every real bug, undefined-behavior hazard, memory leak, data race, integer overflow, and specification mismatch** those passes caught and fixed.

---

## 1. The Verification Architecture

Rather than relying on any single tool, Finch layers five orthogonal verification gates enforced by `./scripts/verify-unsafe.sh` and `cargo test --workspace`:

1. **Workspace-Wide Panic-Freedom (`Cargo.toml` Clippy Lints)**
   - Non-test compiler, runtime, ABI, LSP, formatter, and package-manager code denies `clippy::unwrap_used`, `clippy::expect_used`, `clippy::panic`, `clippy::todo`, `clippy::unimplemented`, and `clippy::unreachable`. Only language-specified fatal traps (such as checked arithmetic overflow or out-of-bounds traps) live in `crates/finch-rt/src/trap.rs`.
2. **100% Mechanical `unsafe`-to-Kani Coverage Gate (`crates/finch-rt/tests/unsafe_kani_coverage.rs`)**
   - Every non-test `unsafe` block, `unsafe fn`, `unsafe extern "C" fn`, and `unsafe impl` in `crates/finch-rt/src/**` (all **1,330** tagged sites—`1,083` across core runtime modules [including `+10` in `collections/string.rs` for `rt_string_from_utf8_array` / `rt_string_from_utf8_lossy_array`, `+1` in `collections/array.rs` for bulk `rt_array_slice`, `+1` in `sync/service.rs` for `rt_make_shared` reply promotion], `+81` in `batteries/`, `+101` in `batteries_sys/` [including `+2` in `http_rt.rs` for `curl_easy_reset` pooling], `+10` in `io/finch_io.rs` for `writeBytes`, `+43` for Linux `io_uring` [`+14` `sched/poller_io_uring.rs`, `+29` `sched/uring_fs.rs`], and `+12` for Linux socket/file/inotify [`+4` `batteries_sys/watch_rt.rs`, `+2` `io/file.rs`, `+6` `io/socket.rs`]) must carry both a `// SAFETY:` invariant comment and an adjacent `// KANI: proof_<name>` traceability tag referencing an actual `#[cfg_attr(kani, kani::proof)]` harness in `crates/finch-rt/src/kani_proofs/`.
   - `cargo test --workspace` mechanically scans `crates/finch-rt/src/**` and fails immediately if any new `unsafe` block is added without a matching Kani proof harness.
3. **Symbolic Bounded Model Checking with Kani 0.68.0 / CBMC 6.11.0 (495 Harnesses across All 13 Crates)**
   - All **13** workspace crates define a `kani-check` Cargo feature so every single `#[cfg_attr(kani, kani::proof)]` harness is type-checked by `rustc`, linted with `cargo clippy --features kani-check --all-targets -- -D warnings`, and smoke-executed under both native `cargo test` and Miri.
   - Real `cargo kani` (CBMC 6.11.0) symbolically verifies **94 harnesses** with **0 failures** across all of `finch-abi` (9/9), all **81** `finch-rt` harnesses covering 100% of runtime `unsafe` code (`61` Slice A + Slice B + `8` `batteries_crypto_regex` + `7` `batteries_sys` + `5` `uring`), and pure ABI/FFI/span kernels in `finch-codegen` (1), `finch-bindgen` (2), and `finch-diagnostics` (1).
4. **Miri Under Both Stacked Borrows and Tree Borrows**
   - `./scripts/verify-unsafe.sh` executes ABI, runtime, FFI shim, lexer, formatter, MIR, diagnostics, and LSP suites under `cargo +nightly miri test` with:
     - `-Zmiri-strict-provenance` (forbidding integer-to-pointer casts with fabricated provenance),
     - `-Zmiri-symbolic-alignment-check` (catching alignment violations even when an allocator happens to return an over-aligned address),
     - `-Zmiri-preemption-rate=0.05` (randomizing thread interleavings to expose concurrency races),
     - leak detection, under **both** Stacked Borrows and `-Zmiri-tree-borrows`.
5. **4-Layer AArch64 Assembly Verification (`crates/finch-rt/src/sched/asm_verify_arm64.rs`)**
   - Because CBMC and Miri cannot step inside raw `global_asm!` blocks, we built a panic-free safe Rust **32-bit ARMv8-A machine-code decoder and checked operational-semantics interpreter** covering all 40 instructions across `_finch_context_switch` / `finch_context_switch` (25 insns), `_finch_task_trampoline` / `finch_task_trampoline` (3 insns), and `_finch_call_on_stack` / `finch_call_on_stack` (12 insns):
     - **Layer A (Live Machine-Code Extraction):** On both macOS arm64 (Mach-O) and Linux arm64 (ELF, `522989d`), reads the actual assembled `u32` words from the compiled function addresses in memory and asserts 1-to-1 equality with the canonical instruction sequences verified symbolically.
     - **Layer B (Symbolic CBMC + Miri Proofs):** 4 Kani harnesses (`2,893` CBMC checks, `0` failures) prove AAPCS64 callee-saved preservation (`x19..=x30`, `d8..=d15`, `sp % 16 == 0`), self-alias safety (`from == to`), trampoline entry and `brk #1` trap on unexpected return, and `finch_call_on_stack` 16-byte stack alignment + frame-record chaining for *arbitrary* unaligned `native_stack_top` pointers and full caller-saved register clobbering.
     - **Layer C (Hardware 20-Register Clobber Torture Test):** Real inline-`asm!` tests on both macOS arm64 and Linux arm64 load 20 distinct 64-bit canary values into `x19..=x28`, `d8..=d15`, `fp`, and `lr`, context-switch into a task that poisons every register, switch back, and verify bit-exact restoration (plus testing `finch_call_on_stack` with an unaligned `initial_sp - 7` pointer).
     - **Layer D (Static Archive Disassembly Gate):** `./scripts/verify-unsafe.sh` runs `nm -g` and `otool -tv` on `target/debug/libfinch_rt.a` on macOS arm64 to verify symbol visibility and exact emitted instructions; on Linux arm64 (`finch-linux-arm64:dev`), `nm` + `objdump -d` verify all 3 ELF symbols (40 instructions, `.type %function`, `.size`, and `.section .note.GNU-stack`).

---

## 2. Factoring a Green-Thread & ARC Runtime for Model Checking

Running real CBMC (`cargo kani`) on a systems runtime is very different from verifying toy pure functions. Early CBMC runs hit four concrete obstacles—and solving them made the production runtime cleaner, smaller, and easier to audit:

1. **Kani 0.68.0 ICEs on `std::sync::Once`, `Mutex`, `thread_local!`, and `stdout`.**
   - *Fix:* Factored `unsafe` pointer, header, hash-bucket, slice, and state-machine logic into small, pure, OS/lock/TLS-free `pub(crate) unsafe fn` production kernels (`rc_dec_step_kernel`, `weak_state_*`, `DestroyWorklist`, `alloc_*_buffer_raw`, `array_get_with_meta`, `dict_insert_with_meta`, `dict_get_with_meta`, `set_insert_with_meta`, `ParkInner`, `SlotTable`, `c_argv_entry`, `invoke_native_thunk_checked`, `c_path_bytes_to_str`, `c_buf_as_slice*`, `decode_service_factory_outcome_raw`). Kani verifies the **actual production `unsafe` functions directly**—not duplicated shadow models—while OS syscalls stay in thin 1-line edge wrappers.
2. **macOS `std::collections::HashMap` calls `CCRandomGenerateBytes` (unsupported foreign function in CBMC).**
   - *Fix:* Pure kernels accept explicit slices/fixed buffers or `BTreeMap`/linear tables, and `codec::escape_json_string` uses a deterministic hex lookup table rather than `format!`.
3. **Untyped heap function-pointer over-approximation.**
   - Loading a `fn` pointer back out of untyped heap metadata (`*dict_meta_ptr` / `*set_meta_ptr` / `*array_meta_ptr`) causes CBMC's points-to analysis to over-approximate it as *every* address-taken function in the crate—exploding state space by pulling SipHash and recursive ARC destructors into every probe iteration.
   - *Fix:* Extracted `array_get_with_meta`, `dict_insert_with_meta`, `dict_get_with_meta`, and `set_insert_with_meta` taking typed metadata arguments directly, letting CBMC verify all 24 Slice A production harnesses in under 2 minutes with zero ICEs. Dictionaries and sets now share `collections/table.rs`, which is generic over the `TableOps` trait, so its proofs supply their own typed operations.
4. **Keeping `global_asm!` out of CBMC while still proving the real assembly.**
   - *Fix:* Gated `global_asm!` blocks with `#[cfg(not(kani))]` (providing stubs for Kani/Miri) while `sched::asm_verify_arm64` decodes the real assembled `u32` words from memory on macOS arm64 (Mach-O) and Linux arm64 (ELF) and proves their exact operational semantics in CBMC.

---

## 3. Real Bugs, UB Hazards, Overflows, and Edge Cases Found & Fixed

Below is the complete ledger of real issues uncovered during our Kani, Miri, and verification passes—organized by category, with the exact harness or flag that caught each one and why conventional tests missed it.

### A. Real CBMC Symbolic Counterexamples

#### 1. `Span::merge` Broke Its Own Contract and Commutativity on Non-Canonical Dummy Spans
- **Where:** `crates/finch-diagnostics/src/span.rs:156-164`
- **Caught by:** Real `cargo kani -p finch-diagnostics --harness proof_span_new_len_and_merge_invariants` (CBMC 6.11.0, 0.83s)
- **Concrete CBMC counterexample:** `f1 = FileId(u32::MAX)` (`FileId::DUMMY`), `a0 = 0`, `a1 = u32::MAX` (`span_a = Span { file: FileId::DUMMY, start: 0, end: u32::MAX }`)
- **What went wrong:** `Span::merge`'s docstring promised *"If both are dummy, returns `Some(Span::DUMMY)`"*, but the implementation checked `self.is_dummy()` first:
  ```rust
  // Before (buggy):
  pub const fn merge(self, other: Self) -> Option<Self> {
      if self.is_dummy() { return Some(other); }
      if other.is_dummy() { return Some(self); }
      ...
  }
  ```
  When `span_a` had `FileId::DUMMY` with non-zero offsets, `Span::DUMMY.merge(span_a)` returned `Some(span_a)` while `span_a.merge(Span::DUMMY)` returned `Some(Span::DUMMY)`—violating both the documented canonical collapse and commutativity (`a.merge(b) == b.merge(a)`).
- **Fix:** Check `if self.is_dummy() && other.is_dummy() { return Some(Self::DUMMY); }` first. Re-verified across all `2^192` `(Span, Span)` pairs (`0 of 79 failed`).
- **Why ordinary tests missed it:** Hand-written tests always construct dummy spans using the `Span::DUMMY` constant (`0..0`), never `Span::new(FileId::DUMMY, 0, u32::MAX)`.

#### 2. Integer-Overflow UB in Guarded-Stack `align_up`
- **Where:** `crates/finch-rt/src/sched/stack.rs:45-48`
- **Caught by:** `finch_rt::kani_proofs::sched::proof_guarded_stack_layout_and_alignment` (CBMC 6.11.0)
- **Concrete counterexample:** Any `requested_usable_bytes > usize::MAX - (page_size - 1)`
- **What went wrong:** `const fn align_up(size: usize, page_size: usize) -> usize` computed `(size + mask) & !mask`, overflowing `usize` *before* reaching the downstream `checked_add(guard_size)` check.
- **Fix:** Replaced with `checked_align_up` and `compute_guarded_stack_layout`, returning `io::ErrorKind::InvalidInput` cleanly on overflow; proven overflow-free over all `usize` in CBMC.
- **Why ordinary tests missed it:** Stack allocation tests only pass realistic stack sizes (`64 KiB`–`8 MiB`).

#### 3. Unchecked Outcome-Buffer Sizing / Potential Out-of-Bounds Read in `rt_service_serve_closure`
- **Where:** `crates/finch-rt/src/sync/service.rs:1184, 1196, 1215`
- **Caught by:** `finch_rt::kani_proofs::scope_and_sync::proof_service_outcome_buffer_and_out_ptr_bounds` (CBMC 6.11.0)
- **Counterexample:** Any service factory `Result<State, E>` where `payload_offset + err_buf_size > result_size`
- **What went wrong:** The stack/heap outcome buffer allocated `(16 + result_size.max(8)).div_ceil(8) + 2` words without accounting for `payload_offset + err_buf_size.max(size_of::<usize>())`, allowing `outcome_ptr.add(16 + payload_offset)` to read/copy past the allocated words.
- **Fix:** Sized via `outcome_buffer_words` using `result_size.max(payload_offset.saturating_add(err_buf_size.max(size_of::<usize>())))` and extracted `decode_service_factory_outcome_raw`; verified in-bounds across symbolic sizes in CBMC.
- **Why ordinary tests missed it:** Existing service tests used small error payloads fitting inside `result_size`.

#### 4. Silent Bucket-Count Truncation & `next_power_of_two()` Overflow in `Dictionary` & `Set`
- **Where:** `crates/finch-rt/src/collections/dict.rs:138-142`, `crates/finch-rt/src/collections/set.rs:115-118`
- **Caught by:** Kani capacity modeling (`proof_dict_capacity_load_factor_and_layout`, `proof_set_capacity_and_layout_invariants`, and `mega_collections_cow::proof_map_checked_capacity_power_of_two_and_load_bound`)
- **Counterexample:** Any `entries > usize::MAX / 4` (e.g., `entries = (usize::MAX / 4) + 1`)
- **What went wrong:**
  ```rust
  // Before (buggy):
  let min_cap = entries.saturating_mul(4).saturating_add(2) / 3;
  min_cap.next_power_of_two().max(MIN_CAP)
  ```
  `saturating_mul(4)` clamped at `usize::MAX`, `/ 3` yielded `usize::MAX / 3`, and `.next_power_of_two()` returned `0x8000_0000_0000_0000`—silently returning a table capacity **smaller than `entries`** (or panicking on overflow in `next_power_of_two` for values `> 1 << 63`).
- **Fix:** Replaced with `checked_capacity_for_entries` / `checked_capacity_for_elements` using `checked_mul(4)?.checked_add(2)? / 3` and `checked_next_power_of_two()` (aborting cleanly on impossible allocation sizes), proven across all `0..=usize::MAX` in CBMC. Both collections now call `table::checked_capacity`, which `proof_table_capacity_and_layout` checks.
- **Why ordinary tests missed it:** No unit test can allocate `usize::MAX / 4` hash-table entries on a real machine.

#### 5. Workspace Dependency DAG Silently Accepted Unknown Roots and Dangling Edges
- **Where:** `crates/finch-pkg/src/workspace.rs:824-841`
- **Caught by:** `finch_pkg::kani_proofs::proof_dag_unknown_root_returns_error`
- **Counterexample:** `compute_topo_order(&BTreeMap::new(), "missing_pkg", false)`
- **What went wrong:** `DfsCtx::visit` wrote `if let Some(pkg) = self.packages.get(name)` and then unconditionally marked `name` visited and pushed `"missing_pkg"` onto `self.order`, returning `Ok(vec!["missing_pkg"])` instead of an error.
- **Fix:** Changed to `let Some(pkg) = self.packages.get(name) else { return Err(WorkspaceError::UnknownPackage { name, available }); };`.
- **Why ordinary tests missed it:** Integration tests always loaded manifests that already validated member existence earlier in the pipeline.

---

### B. Memory Leaks, Null-Pointer UB, and FFI Shim Hardening (Miri & C-ABI Audits)

#### 6. Two Real Heap Memory Leaks on Null Out-Pointers in `finch-rt` Codec C-ABI
- **Where:** `crates/finch-rt/src/codec.rs:928` (`finish_parse`) and `crates/finch-rt/src/codec.rs:1088` (`rt_codec_dec_string`)
- **Caught by:** C-ABI null-pointer audit + Miri leak detection (`miri_ffi_and_core_io_c_abi_null_and_empty_edge_cases`)
- **What went wrong:** Both functions heap-allocated their output (`Box::into_raw(Box::new(RtCodecHandle { ... }))` and `alloc_finch_str(s)`) **before** checking `if !out_dec.is_null()` / `if !out_val.is_null()`. Passing a null out-pointer silently leaked the allocation every time.
- **Fix:** Moved both allocations inside the non-null guard and added Miri regression tests under Stacked and Tree Borrows.

#### 7. Missing Null-Pointer Guard Before `slice::from_raw_parts` in `read_finch_string`
- **Where:** `crates/finch-rt/src/io/finch_io.rs:38-40`
- **Caught by:** `finch_rt::kani_proofs::ffi_and_io::proof_finch_io_string_and_error_encoding`
- **What went wrong:** Passed `rt_string_bytes_ptr(handle)` directly to `slice::from_raw_parts(ptr, len)` without checking `ptr.is_null()`—instant UB in Rust even when `len == 0`.
- **Fix:** Guarded with `if ptr.is_null() { return String::new(); }` before creating the slice.

#### 8. Generated Rust FFI Shim UB Guards (`finch-bindgen`)
- **Where:** `crates/finch-bindgen/src/shim_gen.rs`
- **Caught by:** Miri Stacked & Tree Borrows (`crates/finch-bindgen/tests/miri_ffi_shims.rs`) + Kani `proof_ffi_slice_parts_guard_invariants` & `proof_free_buf_guard_invariants`
- **What was hardened:**
  - Added `len > isize::MAX as usize` guard in generated `__finch_bytes_from_parts` (in addition to `len == 0` / null-pointer protection).
  - Added `len > cap || cap > isize::MAX as usize` guard before `Vec::from_raw_parts` in generated `free_buf`.
  - Added `.is_aligned()` checks before pointer dereference/write in `drop_shim`, `drop_hook`, `&self`/`&mut self`/`self` receivers, opaque handle parameters, and out-pointers.
  - Extracted `len` and `cap` *before* calling `md.as_mut_ptr()` in `__finch_into_owned_buf` to avoid Stacked Borrows tag invalidation of the data pointer.

---

### C. Strict Provenance & Stacked Borrows Violations (Miri)

#### 9. Narrowed Field Provenance on `BufferHeader` Trailing Payload (`799c676`)
- **Where:** `crates/finch-abi/src/header.rs:535`
- **Caught by:** Miri (`-Zmiri-strict-provenance`)
- **What went wrong:** Taking `addr_of_mut!(inline.header)` narrowed pointer provenance strictly to the `BufferHeader` field, making subsequent pointer arithmetic into the trailing `elems` payload UB under Stacked Borrows.
- **Fix:** Derived the header pointer from the whole allocation (`addr_of_mut!(inline).cast::<BufferHeader>()`) matching heap-allocated `BufferHeader` buffers.

#### 10. Pointer-to-Integer Provenance Laundering in Cycle Collector, Codecs, and Tests
- **Where:** `crates/finch-rt/src/arc/cycles.rs` (`799c676`), `crates/finch-rt/src/codec.rs` (`799c676`), `crates/finch-rt/tests/sync_and_scopes.rs:631-2434` (`#198`), `crates/finch-rt/src/kani_proofs/scope_and_sync.rs:643-665` (`#198`)
- **Caught by:** Miri (`-Zmiri-strict-provenance -Zmiri-symbolic-alignment-check`)
- **What went wrong & fixes:**
  - Replaced `ptr as usize` map keys with `.addr()` across `TaskSuspectList` and Bacon–Rajan trial deletion so provenance is never exposed unnecessarily.
  - Wrapped heap-allocated child `RtCodecHandle` pointers in `OwnedCodecHandle(*mut RtCodecHandle)` rather than round-tripping through `usize`.
  - Replaced dummy sentinel casts (`41 as *mut u8`) in `sync_and_scopes.rs` with `std::ptr::without_provenance_mut(...)`.
  - Fixed a Stacked Borrows re-borrow invalidation in `scope_and_sync.rs` where caching `addr_of_mut!(err_kind)` across a direct write `err_kind = 0;` invalidated the raw pointer's borrow tag.

---

### D. Frontend, Lexer, LSP, and Sema Bugs Found by Symbolic Proofs & Audits

#### 11. Overlapping Token Spans on Interpolated Multiline Strings
- **Where:** `crates/finch-syntax/src/lexer/strings.rs:465`
- **Caught by:** `finch_syntax::kani_proofs::smoke_lex_all_spans_monotonic_non_overlapping`
- **Counterexample:** `"""\na\(x)\n"""`
- **What went wrong:** `lex_multiline_string` pushed `(open_end, close_start)`—the *entire* multiline string body span—onto every `RawPart::Text`, so `StringSegment("a")` spanned `4..10` while the following `InterpStart` started at `5..7`, violating monotonic non-overlapping token spans (`prev.end <= next.start`).
- **Fix:** Tracked exact `seg_start` across each `RawPart::Text` (`(seg_start, esc_start)` before interpolations and `(seg_start, close_start)` after the last interpolation). Removed the multiline exemption from all lexer Kani proofs and added `smoke_lex_multiline_interp_spans_and_multibyte_e0005_boundary`.

#### 12. Mid-UTF-8-Codepoint Diagnostic Span on Under-Indented Multibyte Multiline Strings
- **Where:** `crates/finch-syntax/src/lexer/strings.rs:444`
- **Caught by:** Formalizing UTF-8 char-boundary span invariants in `finch_syntax::kani_proofs`
- **Counterexample:** `"""\né\n    """` or `"""\n🦀\n    """`
- **What went wrong:** `line.byte_start + line.leading_ws.len().max(1)` computed `byte_start + 1` whenever `leading_ws` was empty—landing right in the middle of a 2-, 3-, or 4-byte UTF-8 character for `E0005`'s primary diagnostic label.
- **Fix:** When `leading_ws` is empty, advance by `ch.len_utf8()` of the first character at `line.byte_start`, guaranteeing every `E0005` label lands on valid UTF-8 char boundaries.

#### 13. Lone `\r` at EOF Divergence in LSP UTF-16 Position Mapping
- **Where:** `crates/finch-lsp/src/position.rs`
- **Caught by:** `finch_lsp::kani_proofs::smoke_utf16_to_byte_pos_equivalence_and_round_trip`
- **Counterexample:** Source text ending in a lone `'\r'` without a following `'\n'`
- **What went wrong:** `utf16_pos_to_byte_offset_str` stripped a trailing `'\r'` even when not paired with `'\n'`, diverging from `SourceFile::line_range` and causing off-by-one cursor positions on bare-CR lines.
- **Fix:** Strip `'\r'` strictly as part of `\r\n`, preserving exact agreement with `SourceFile::line_range`.

#### 14. `E0337` Instead of `E0214` on Unimported Stdlib Static Calls
- **Where:** `crates/finch-sema/src/infer.rs:4331`
- **Caught by:** Unified stdlib semantic audit (`stdlib_typecheck.rs`)
- **Counterexample:** Calling `time.Duration.seconds(5)` without `import time`
- **What went wrong:** The unimported-module diagnostic only matched single-segment `Ident` receivers, missing `FieldAccess { receiver: Ident("time"), field: "Duration" }` and reporting a confusing `E0337: cannot find value 'time'` instead of `E0214: module 'time' is not imported`.
- **Fix:** Extended receiver inspection to recognize nested module-qualified type calls cleanly.

#### 15. LSP & Parser Invariant Bugs Caught by the Comprehensive 115-Test LSP Matrix & Kani Proofs
- **Where:** `crates/finch-lsp/src/workspace.rs`, `crates/finch-lsp/src/analysis/{goto.rs,mod.rs}`, `crates/finch-syntax/src/parser/expr.rs:35,444`
- **Caught by:** `finch_lsp::kani_proofs` (3 new workspace/discovery harnesses) + `lsp_features_comprehensive.rs`, `lsp_incremental_and_recovery.rs`, `project_discovery_matrix.rs`, and `repo_every_finch_file_e2e.rs`
- **What went wrong & fixes:**
  - **Manifestless script isolation & discovery boundaries (`workspace.rs`):** Manifestless multi-entrypoint directories (e.g., `examples/`) previously merged all standalone scripts into one `"main"` module and descended into nested `finch.toml`/`Cargo.toml` sub-packages. Replaced with bounded AST-aware classification (`SingleFile` vs `Directory` vs `ManifestStandalone`) and locked down by 3 new symbolic Kani proofs (`proof_manifestless_dir_classification_invariants`, `proof_manifest_file_scope_never_drops_outside_src_or_bin`, `smoke_subdir_ignore_and_import_climb_predicates`) plus a repo-wide e2e test verifying 0 diagnostics across all 32 `.finch` files under `examples/**` and `stdlib/**`.
  - **Multi-ancestor path canonicalization for unsaved overlays (`workspace.rs`):** On macOS (`/var` -> `/private/var`), opening an unsaved file inside a not-yet-created subdirectory (`src/helpers/extra.finch`) failed `strip_prefix` because `canonical_or_normalized` only canonicalized 1 parent level. Fixed to walk up arbitrary ancestors to the deepest existing directory.
  - **Non-existent root URI & symlink directory crawl guard (`workspace.rs`):** Hover/query requests on a non-existent root-level URI (`file:///nonexistent_virtual_file.finch`) previously fell back to `PackageRootKey::Directory { root_dir: "/" }` and recursively crawled the filesystem root. Guarded `snapshot_for_uri` against un-opened non-existent URIs, forbade classifying filesystem roots (`parent.is_none()`) as multi-file package directories, switched bounded directory traversal to `entry.file_type()` (avoiding symlink cycles), and capped recursion depth & visited directories.
  - **Local reference `includeDeclaration: false` & LHS reassignment writes (`analysis/goto.rs`):** `collect_local_refs_in_stmt` unconditionally emitted pattern binding declarations even when `includeDeclaration: false`, while `collect_local_in_assign_target` skipped `HirAssignTarget::Local(id)` writes (`acc = acc + 1`). Fixed both so `references` respects `includeDeclaration` for all locals and reports every LHS local write as `DocumentHighlightKind::Write`.
  - **Parser swallowing `///` doc comments after field defaults (`finch-syntax/src/parser/expr.rs`):** `parse_expr_bp` and `parse_postfix` called `skip_stray_doc_comments()` before deciding whether the expression continued, discarding `///` doc comments on a member declared immediately after a default-valued field (`pub let y: Int = 0`). Fixed by restoring the token cursor if no postfix or infix continuation follows.
  - **Complete unified stdlib module list (`analysis/mod.rs`):** Expanded `STDLIB_MODULES` to all 35 unified stdlib modules (up from 11 before Wave 1/Wave 2) and added `import ` module-name completion.

#### 16. Permanent Regression Proofs Locked Into Kani
In addition to new findings, we encoded symbolic Kani regression proofs locking down earlier critical runtime fixes so they can never regress:
- **CoW 70 TB OOM Capacity Explosion:** `mega_collections_cow::proof_array_cow_shared_spare_capacity_no_2x_explosion` proves that pushing into a shared `Array` with spare capacity (`strong > 1 && len < cap`) clones at exact capacity `cap` rather than doubling exponentially.
- **Scope Normal-Drain Unstarted-Task Cancellation (`f234523`):** `mega_sched_arm64::proof_scope_drain_regression_f234523_unstarted_tasks` proves that normal scope exit waits for spawned tasks without erroneously marking unstarted tasks cancelled.
- **Mechanical Coverage Gate Self-Test:** On its very first run, `crates/finch-rt/tests/unsafe_kani_coverage.rs` immediately caught a missing `// KANI:` tag on a newly factored `dict_get_with_meta` function (`dict.rs:606`), proving the enforcement mechanism works automatically.

---

### E. Wave 1 & Wave 2 Runtime Batteries, Concurrency, and Proof-Integrity Fixes

As Finch expanded from 11 to 35 standard library modules (crypto, TLS, bignum, compression, regex, filesystem, watch, datetime/TZif, SQLite/Postgres/MySQL/Redis, HTTP, and process management), verification audits caught and fixed the following additional issues:

#### 17. Eliminating Fake `#[cfg(any(miri, kani))]` Mocks & `#[cfg(not(kani))]` Proof Exclusions (`6c8e824`, `457ce99`)
- **Where:** `crates/finch-rt/src/batteries_sys/{http_rt.rs,sqlite_rt.rs,fs_rt.rs,watch_rt.rs,datetime_rt.rs,wire_sys.rs}`, `crates/finch-rt/src/kani_proofs/batteries_sys.rs`, `crates/finch-rt/tests/batteries_sys_test.rs`
- **Caught by:** Proof-integrity audit of Wave 1C/2A runtime verification coverage
- **What went wrong:**
  - Initial `batteries_sys` modules (`633a764`) gated entire `os_impl` modules behind `#[cfg(not(any(miri, kani)))]` and substituted fake mock responses under Miri and Kani: `fs_rt.rs` returned `b"mock"`, fake metadata/directory entries, and fake `/tmp` paths; `http_rt.rs` returned synthetic HTTP 200 responses with `"x-mock-method"`; `sqlite_rt.rs` returned fake handle `1` and synthetic `"val"` rows; `watch_rt.rs` synthesized a `VNODE_NOTE_WRITE` event for the first path; and `datetime_rt.rs` returned a hardcoded timestamp (`1_700_000_000, 123_456_789`) and a fake 44-byte `TZif2` stub.
  - Because `os_impl` was gated as a whole, **real pure-Rust `unsafe` code** was inadvertently hidden from Miri and CBMC: libcurl's `unsafe extern "C"` callbacks (`body_write_cb`, `header_write_cb`) in `http_rt.rs` and SQLite's raw column marshaling and `pzTail` offset logic (`sqlite_text_from_raw`, `sqlite_blob_from_raw`, `sqlite_next_stmt_offset`) in `sqlite_rt.rs`.
  - In addition, `6c8e824` (while rightly introducing `Once`-free raw allocation kernels `alloc_u8_array_raw_from_parts` / `alloc_string_buffer_raw` for CBMC) temporarily wrapped **5** `String`/`Vec` check blocks (plus a `BTreeSet` import) inside `#[cfg(not(kani))]` inside `kani_proofs/batteries_sys.rs`, leaving those branches invisible to `cargo kani`.
- **Fix (`457ce99`):**
  - Factored `body_write_cb`, `header_write_cb` (`BodyAccumulator`, `HeaderAccumulator`), `sqlite_text_from_raw`, `sqlite_blob_from_raw`, and `sqlite_next_stmt_offset` out to the ungated module roots so production, Miri (Stacked + Tree Borrows via `miri_real_unsafe_http_and_sqlite_kernels`), and Kani CBMC execute the **exact same `unsafe` functions**.
- **ARC Borrowed Runtime Args, Overwritten `Call` Destinations, and Cross-Task `MakeShared` Barriers (`arc_elaborate.rs`, `term.rs`, `service.rs`, `builtins.rs`, `array.rs`):**
  - `arc_elaborate` now distinguishes borrowed (`+0`) vs consumed (`+1`) arguments via `callee_consumes_arg` (eliminating spurious `RcInc` and leaked `Move` temporaries on runtime calls) and redirects overwritten initialized `TerminatorKind::Call` destinations through `call_ret_tmp` for strict replacement ordering on `ok` landing pads (locked down by `arc_elaborate_runtime_borrows_and_overwritten_call_dest`).
  - Removed duplicate `rt_rc_inc(env_ptr)` in `finch-codegen` for `HandoffMode::Transfer` closure spawns (`rt_scope_spawn`, `rt_service_call`), promoted `rt_service_call_closure` ARC reply handles to `Shared` on the actor thread before crossing the reply channel, and emitted `MakeShared` in `Mutex.update` / `Mutex.withLock` before releasing the lock.
  - Upgraded `rt_array_slice` to single `copy_nonoverlapping` + optional retain loop and lowered `Array.slice` to clamped `rt_array_slice` (verified by `zero_live_allocations_after_array_push_slice_and_utf8_loops`, Miri Stacked + Tree Borrows, and Kani `proof_array_layout_and_cow_operations`).
  - Removed all 5 `#[cfg(not(kani))]` exclusions inside `kani_proofs/batteries_sys.rs` proof harnesses (retaining only the standard `#[cfg(all(feature = "kani-check", not(kani)))]` shim import and `run_smoke_proofs()` runner).
  - Restricted `#[cfg(any(miri, kani))]` strictly to irreducible external C/kernel syscall boundaries returning honest `Err((FS_ERR_OTHER, "... unavailable under Miri/Kani"))` errors (after preserving all pure-Rust input validation; `watch_rt.rs` still returns `Ok(vec![])` for an empty path list, and `datetime_rt::now_utc_parts` returns `(0, 0)` because its fixed 12-byte wire format has no error tag).
  - Replaced Unicode `str::trim()` / `split_once(':')` in `parse_http_header_line` (`wire_sys.rs`) with byte-level RFC 9110 ASCII OWS trimming (`' '` and `'\t'` only), preventing non-ASCII whitespace stripping in HTTP headers and keeping CBMC verification fast (4.5s).

#### 18. Concurrent Non-Atomic Refcount Data Race on Module-Level `let` ARC Constants (`457ce99`)
- **Where:** `crates/finch-mir/src/lower_hir/expr.rs` (`lower_module_let`)
- **Caught by:** Concurrent Redis/HTTP green-thread testing (e.g., `let HEADER = "PING\r\n"`)
- **What went wrong:** Module-level `let` bindings holding ARC-managed values (`String`, `[T]`, structs containing ARC fields—both compile-time `ConstValue` entries and runtime-initialized `init` expressions) were lowered in `Local` (non-atomic) reference-count mode without being promoted to shared atomic RC mode (only `ModuleAtomic` and service handles returned specialized shared handles). Reading or cloning such a constant concurrently from green threads scheduled on different OS worker threads risked non-atomic refcount data races.
- **Fix:** Whenever `lower_module_let` produces a value on a live block whose MIR type satisfies `mty.needs_arc(&self.ctx.module)`, it now assigns into a temporary and emits `MakeShared` (`rt_make_shared`) so the value is immediately promoted to atomic RC mode before being shared across tasks.

#### 19. Hardware Guard-Page Detection of 64 KiB Green-Thread Stack Overflow (`9907215`)
- **Where:** `crates/finch-rt/src/sched/stack.rs` (`GuardedStack::allocate_default`)
- **Caught by:** `GuardedStack`'s `PROT_NONE` hardware guard page during native compression/TLS execution
- **What went wrong:** `flate2`/`miniz_oxide`'s `CompressorOxide` allocates a `~190 KiB` stack frame, overflowing the initial `DEFAULT_TASK_STACK_BYTES` (`64 KiB`) green-thread stack. The hardware guard page intercepted the overflow immediately at the page boundary instead of silently corrupting adjacent heap or stack memory.
- **Fix:** Raised `GuardedStack::allocate_default()` to `DEFAULT_RUNTIME_TASK_STACK_BYTES = 1024 * 1024` (**1 MiB** virtual reservation). Because anonymous `mmap` pages are demand-paged by the OS kernel, untouched stack space consumes zero physical RAM (keeping idle physical footprint at roughly one host page, ~16 KiB on macOS arm64), while providing headroom for `flate2`/`miniz_oxide`, `rustls`, `argon2`, `regex`, `sqlite3`, and `libcurl` in both debug and release builds.

#### 20. Infinite Recursion in Sema `onExit`/`Drop` Checker on Recursive Nominal Types (`2ca5ac4`)
- **Where:** `crates/finch-sema/src/exit_check.rs` (`ty_has_drop` -> `ty_has_drop_guarded`)
- **Caught by:** Adding recursive `[TomlValue]` and `[Asn1Value]` enum payloads (`stdlib/toml`, `stdlib/asn1`)
- **What went wrong:** `ty_has_drop` recursively inspected `Ty::Struct` fields and `Ty::Enum` case payloads without tracking visited `DefId`s, causing unbounded recursion and compiler stack overflow on self-referential nominal types (e.g., `enum Value { case list([Value]) }` or `struct Node { var children: [Node] }`).
- **Fix:** Added a `visited: &mut HashSet<DefId>` cycle guard in `ty_has_drop_guarded` so each nominal definition is walked at most once (while still accurately rejecting recursive enums that genuinely reach a `Drop` class when overwritten inside `onExit`). Locked in with `reassigning_recursive_enum_collections_terminates` in `crates/finch-sema/tests/closures_isolation_exit_meta.rs`.

#### 21. Unimported Stdlib Module Trait Method Ambiguity (`457ce99`)
- **Where:** `crates/finch-sema/src/infer.rs` (`check_instance_method_call`)
- **Caught by:** Repo-wide LSP diagnostic gate (`crates/finch-lsp/tests/repo_every_finch_file_e2e.rs`) scanning all repo `.finch` files
- **What went wrong:** `lookup_trait_method_on_ty` returned matching trait conformances declared in unimported stdlib modules (e.g., `sql.ToSqlValue` vs `sqlite.ToSqlValue`), triggering false `E0278` ambiguity errors when only one module was in scope.
- **Fix:** When `trait_hits.len() > 1`, `check_instance_method_call` now narrows candidates to traits defined in `self.module_id` or `m.imports` (when non-empty).

#### 22. Wave 1 & Wave 2 Module Loader, Stdlib, and Runtime Integration Fixes (`a773394`, `6d42004`, `acca888`, `457ce99`)
- **Multi-module embedded stdlib loading (`crates/finch-sema/src/module_loader.rs`, `a773394`):** `load_package` previously skipped any embedded stdlib file whose source text matched a user input file, breaking multi-module packages such as opening `stdlib/` itself in `finch-lsp` (where `stdlib.crypto` imports `encoding` while `stdlib.encoding` is also loaded as a user module). Scoped deduplication to single-module self-checks (`input.modules.len() == 1`).
- **Missing embedded transport module (`crates/finch-sema/src/module_loader.rs`, `6d42004`):** Wired `stdlib/io/transport.finch` into `STD_IO`'s `IO_FILES` so `ByteTransport` and proxy abstractions are embedded automatically.
- **Infallible top-level HMAC helpers (`stdlib/hash/hash.finch`, `acca888`):** Changed `hmacSha256` and `hmacSha512` to be infallible, matching HMAC's arbitrary-key-length semantics.
- **Scoped listener cleanup in transport tests (`stdlib/io/transport.finch`, `457ce99`):** Replaced `io.withListener` calls with `tpWithListener` wrapping `scoped { ... } onExit: { listener.close() }`.

#### 23. Wave 1 & Wave 2 Runtime Kani Proof Coverage (`9d22657`, `633a764`, `9907215`, `c7a0921`, `457ce99`)
- **`kani_proofs/batteries_crypto_regex.rs` (10 CBMC harnesses):**
  - `proof_batteries_wire_read_and_alloc_u8_array` & `proof_batteries_wire_ok_and_err_encoding`: null-handle, live `Array<UInt8>` / `String` / non-`u8` array reads, strict provenance, and `[1, ..payload]` / `[0, code, ..msg]` framing.
  - `proof_batteries_crypto_param_and_bounds_guards`: CSPRNG (`MAX_RANDOM_BYTES`), HKDF-SHA256 (`MAX_HKDF_SHA256_LEN`), AEAD key/nonce lengths, X25519 all-zero check (`is_all_zero_32`), and Argon2 (`MIN_ARGON2_SALT_LEN`, `m`, `t`, `p`) across all `i64` inputs.
  - `proof_batteries_compress_param_and_limit_guards`: algorithm, level (`0..=9`), and decompression `max_out` zip-bomb cap arithmetic (`take_limit == max_out + 1`, overflow-free up to `MAX_DECOMPRESS_LIMIT`).
  - `proof_batteries_regex_flags_and_wire_payloads`: flag decoding, limit validation, and big-endian wire encoders.
  - `proof_batteries_mem_ct_eq_and_volatile_wipe`: constant-time `ct_eq_slices` / `rt_batt_mem_ct_eq` (branchless XOR + `core::hint::black_box`) and `volatile_zero_bytes` / `wipe_u8_array_in_place_if_unique` (`core::ptr::write_volatile` + `SeqCst` `compiler_fence`), proving in-place scrubbing occurs **only** when `strong == 1` so shared CoW aliases are never mutated.
  - `proof_batteries_mem_secret_bytes` & `proof_batteries_mem_secret_bytes_copy`: `rt_mem_secret_bytes` marks an array with one owner in place and copies any other. The callback it installs overwrites every byte on the last release, and another owner keeps its bytes. `proof_array_release_unvisited` covers a secret array that the cycle collector frees.
  - `proof_batteries_tls_wire_parsing_and_encoding`: `rustls` sans-IO client config/ALPN parsing and IO-step/session-info wire encoders.
  - `proof_batteries_bignum_validation_and_encoding`: radix/shift/exponent bounds guards and signed pair/triple wire encoders.
  - *(Note: `Float64.toBits()` / `Float64.fromBits(_:)` and IEEE-754 predicates are lowered via zero-cost bitcast and integer masks in `crates/finch-mir/src/lower_hir/builtins.rs`, while `crates/finch-rt/src/batteries/math_rt.rs` contains zero `unsafe` blocks.)*
- **`kani_proofs/batteries_sys.rs` (7 CBMC harnesses, zero `#[cfg(not(kani))]` exclusions):**
  - `proof_batt_sys_u8_array_and_string_handles`: null handles, `Once`-free raw allocation kernels, `WireReader`/`WireWriter` bounds, and ok/err framing.
  - `proof_batt_sys_fs_op_validation_and_metadata`: op/flag validation, 27-byte metadata layout, path/temp-affix validation, directory listing framing, and 128-bit hex formatting.
  - `proof_batt_sys_watch_wire_and_diff`: timeout clamping, symbolic vnode `fflags` classification, and bounded path wire decoding.
  - `proof_batt_sys_datetime_and_tz_validation`: 12-byte big-endian UTC timestamp encoding, pre-epoch normalization, and strict TZif path-traversal rejection (`../`, leading `/`, NUL).
  - `proof_batt_sys_sqlite_tlv_and_flags`: `SQLITE_OPEN_FULLMUTEX` flag mapping, return-code clamping, open-path resolution, and direct CBMC verification of production `sqlite_text_from_raw`, `sqlite_blob_from_raw`, and `sqlite_next_stmt_offset`.
  - `proof_batt_sys_http_wire_and_headers`: method/URL/header CRLF-injection rejection, version mapping, status clamping and the request wire.
  - `proof_batt_sys_http_socket_callback`: production `unsafe extern "C"` `socket_cb`, with one entry for each socket that libcurl waits for.
  - `proof_batt_sys_http_body_callback`: production `body_write_cb`, including null pointers, `size * nmemb` overflow, the `MAX_RESP_BODY_BYTES` 64 MiB cap and a limit of the caller.
  - `proof_batt_sys_http_header_value` and `proof_batt_sys_http_header_reset`: production `header_write_cb`, including null pointers, `size * nmemb` overflow, a value that is not UTF-8, the report of a line that is no header, and the reset by the next status line.
  - `proof_batt_sys_process_wire_and_validation`: `clamp_pipe_read_max` (`1..=16 MiB` across all `i64`), `ErrorKind` code mapping, fixed-size spawn (13-byte) and wait (7-byte) wire encoders, and empty-spec rejection. *(Windows `PATHEXT` helper `which_candidate_names` in `process_rt.rs` is not yet included in this CBMC harness.)*

#### Nested closure environments kept a non-atomic count across tasks
- **Where:** `crates/finch-rt/src/arc/header.rs` (`rt_make_shared_leaves`)
- **Caught by:** Concurrent GET requests against `http.Server`, once `Router` began wrapping each handler in a second closure
- **What went wrong:** On a transfer to a child task, `rt_make_shared_leaves` promoted only objects whose descriptor has the `Send` flag. A closure's type does not describe its captures, so an environment holding another closure never has that flag. Its count stayed non-atomic even though the front end had proved the closure shareable and several tasks held it. The count then reached zero early or was retained after death.
- **Fix:** Only a class without `Send` is private by itself. An unflagged environment, buffer or box stays local if it reaches one and is promoted otherwise. `leaves_promotion_follows_what_an_unflagged_environment_holds` checks both outcomes, including under Miri. `crates/finchc/tests/shared_closures.rs` runs nested closures in 24 tasks in both profiles. No Kani harness builds this object graph.

---

### F. Wave 3 Linux arm64 (`aarch64-unknown-linux-gnu`) & `io_uring` Verification (`522989d`, `9594844`, `02b0ba4`)

Wave 3 brought native Linux arm64 support with an `io_uring`-first scheduler reactor (`IoUringPoller`), thread-local `uring_fs` engine, and end-to-end verification inside Colima Docker (`finch-linux-arm64:dev`, Linux kernel `6.8.0-64-generic`, `aarch64`, `PAGESIZE=4096`).

#### 24. Linux arm64 ELF AArch64 Assembly Verification (`522989d`)
- **Where:** `crates/finch-rt/src/sched/{context_arm64.rs,asm_verify_arm64.rs,stack.rs}`
- Added Linux ELF `global_asm!` definitions for `finch_context_switch` (25 insns), `finch_task_trampoline` (3 insns), and `finch_call_on_stack` (12 insns)—the exact same 40 AAPCS64 instructions as macOS Mach-O—annotated with `.type ..., %function`, `.size`, and `.section .note.GNU-stack` (marking stacks non-executable).
- Enabled Layer A live opcode extraction (`asm_verify_arm64.rs`) and Layer C 20-register hardware callee-saved clobber tests (`context_arm64.rs`) on Linux arm64 alongside macOS arm64; verified all 3 ELF symbols (40 insns) via `nm` + `objdump -d` on Colima Linux `6.8.0-64-generic`.
- Updated `stack.rs` to compute guard size via `page_size.max(GUARD_PAGE_BYTES_LINUX)` and verified `GuardedStack` hardware tests on Linux arm64's 4 KiB page size.

#### 25. `io_uring` Completion & Cancellation Memory-Safety Proofs (`kani_proofs/uring.rs`, `522989d`, `9594844`)
- **Where:** `crates/finch-rt/src/kani_proofs/uring.rs`, `crates/finch-rt/src/sched/{poller_io_uring.rs,uring_fs.rs}`, `scripts/verify-unsafe.sh`
- **+5 new CBMC harnesses** (**5/5 PASS**, **590 total CBMC checks**, 0 failures; wired into `./scripts/verify-unsafe.sh` in `9594844`), covering **+43** new non-test `unsafe` sites (`+14` `poller_io_uring.rs`, `+29` `uring_fs.rs`):
  - `proof_uring_user_data_tag_roundtrip` (`0/144` checks): proves 64-bit `user_data` packing/unpacking is a lossless bijection across all 7 `UringTag` variants and any 60-bit payload (`<= PAYLOAD_MASK`), and that out-of-range 4-bit tags (`7..=15`) decode to `None`.
  - `proof_uring_inflight_buffer_ownership_lifecycle` (`0/104` checks): proves the in-flight bounce-buffer ownership state machine prevents kernel DMA use-after-free and double-free across every interleaving of CQE arrival and early waiter cancellation/resumption—normal path (`Pending -> Completed -> Reclaimed`), early cancel (`Pending -> Abandoned -> Reclaimed`, keeping the heap-owned `Box<[u8]>` / `Box<AcceptStorage>` / `Box<sockaddr_storage>` pinned and queuing `IORING_OP_ASYNC_CANCEL` until the late CQE arrives), and duplicate CQE/resume idempotence. In `IoUringPoller`, `ring_state` is also declared before `in_flight` to enforce safe Rust drop ordering (tearing down the ring before dropping buffers).
  - `proof_uring_timespec_and_errno_conversion` (`0/145` checks): proves `Timespec` clamping, `i32::MIN`-safe CQE errno conversion, `clamp_io_len`, and `is_uring_unavailable_errno` never overflow or panic for any input.
  - `proof_uring_linked_read_timeout_classification` (`0/97` checks): proves `classify_linked_read_outcome` (`IOSQE_IO_LINK` `Read` + `LinkTimeout`, draining both CQEs before returning) cleanly distinguishes completed reads, timeouts (`-ECANCELED` + `-ETIME`/`0`), and other POSIX errors.
  - `proof_uring_epoll_mask_and_deadline_bounds` (`0/100` checks): proves `epoll_mask_flags` and `deadline_to_epoll_timeout_ms` (used by the transparent `epoll` + `eventfd` fallback when `io_uring_setup` returns `ENOSYS`/`EPERM`) stay within `epoll_wait`'s `[-1, i32::MAX]` contract without busy-spinning on sub-millisecond positive durations.

#### 26. Linux Portability, `ETXTBSY`, and Concurrency Hazards Caught & Fixed (`522989d`, `02b0ba4`, `c61f004`)
- **Docker 28 default seccomp blocking `io_uring_setup` (`EPERM`):** On Colima Linux `6.8.0-64-generic`, Docker 28's default seccomp profile rejected `io_uring_setup` with `EPERM`. `IoUringPoller` transparently fell back to `epoll` (`sched_and_io` 13/13), while `scripts/test-linux-arm64-colima.sh` probes `io_uring_setup` and automatically passes `--security-opt seccomp=unconfined` when needed so live `io_uring` (`is_io_uring_active() == true`, `uring_fs::is_available() == true`) is exercised.
- **Linux parallel-link `ETXTBSY` (errno 26) race (`crates/finch-codegen/src/link.rs`, `02b0ba4`):** Holding an open writable `NamedTempFile` FD in the parent process across concurrent sibling `fork`/`exec` calls triggered Linux `ETXTBSY` (Rust #114554) during parallel test linking. Fixed by staging linked outputs to a unique non-pre-opened `.finch-out-<pid>-<seq>.tmp` path guarded by an RAII `StagedFileGuard` and atomically installing via `fs::rename`.
- **BSD-only `sockaddr_in.sin_len`, duplicate `EOPNOTSUPP`, and `SIGPIPE` (`crates/finch-rt/src/io/socket.rs`, `02b0ba4`):** Gated `sockaddr_in.sin_len` to `target_os = "macos"`, gated duplicate `libc::EOPNOTSUPP` (`== libc::ENOTSUP == 95` on Linux) to `not(target_os = "linux")`, added `send_socket_nonblock` using `libc::send(..., MSG_NOSIGNAL)` on Linux, and switched `socket`/`socketpair`/`accept4` to atomic `SOCK_NONBLOCK | SOCK_CLOEXEC`.
- **Single-worker deadlock & FD-reuse avoidance (`io/file.rs`, `io/socket.rs`, `02b0ba4`):** Routed Linux `Socket::connect_ipv4` through `IoUringPoller::uring_connect` while keeping `read`/`write`/`accept` on `PollAdd`/`PollRemove` readiness so concurrent `close()` wakes parked tasks without FD-reuse races; routed `File` ops through `IoUringPoller`/`uring_fs` using `try_lock` on `stream_lock` with `BlockingPool` fallback under contention to prevent single-worker deadlock.
- **Safe unaligned `inotify_event` parsing (`batteries_sys/watch_rt.rs`, `02b0ba4`):** Linux `inotify_init1(IN_NONBLOCK | IN_CLOEXEC)` reads via `uring_fs::read_with_timeout` (with `libc::poll` wait when `IN_NONBLOCK` returns immediate `EAGAIN` with remaining timeout) and parses `inotify_event` records from byte slices with zero `unsafe` (`+4` `unsafe` sites strictly for `inotify` syscalls).
- **Hardcoded macOS target in `.meta` cache test (`crates/finchc/tests/plan_milestones_e2e.rs:510`, `c61f004`):** Replaced hardcoded `target: Some("aarch64-apple-darwin")` with host target selection (`target: None`) so the `.meta` cache invalidation test passes on Linux arm64 as well. That cache of `finchc` has since been removed. The four invalidation harnesses moved to `finch-sema` with the comparison of two summaries, and the four harnesses of the cache's source fingerprint went with it.
- **`unsafe_kani_coverage.rs` multiline attribute parser quirk:** Noted during `522989d` that `unsafe_kani_coverage.rs` expects `#[cfg(test)]` directly above `mod tests {` when `rustfmt` wraps a multiline `#[cfg(all(...))]`.

#### 27. M:N Scheduler Multi-Core Wakeup Coalescing & `batteries_sys` Foreign-Call Handoff (`fix/sched-multicore-wake-and-foreign`)
- **Duplicate `WorkerSlot` wakeup on Worker #1 in tight spawn bursts (`crates/finch-rt/src/sched/worker.rs`):** `WorkerSlot::wake()` set `wake_signal = true` and called `notify_one()`, while `control.state` remained `WorkerState::Idle` until the OS kernel actually scheduled that thread (~20–50 µs later). Rapid `scope.spawn` loops repeatedly scanned from index `0`, observed `w[1].state == WorkerState::Idle` every time, and notified `w[1]` on every spawn—leaving Workers `2..N` asleep until their 5 ms `wait_timeout`. Added `WorkerSlot::try_wake_unnotified(&self) -> bool` and updated `wake_idle_worker`, `wake_or_spawn_for_handoff`, and `wake_worker_with_work` to skip already-notified workers so bursts fan out immediately across distinct cores. Spare-worker spawning in `wake_idle_worker` and `wake_or_spawn_for_handoff` now checks `idle_or_waking_count` against `available_permits` (and `snapshot.len() < worker_permits`), preventing spurious spare OS threads when all initial `Idle` workers are simply in transit with `wake_signal == true`.
- **Missing `InForeign` -> `HandedOff` bracketing on blocking `batteries_sys` C/OS calls (`crates/finch-rt/src/sched/worker.rs`, `batteries_sys/{http_rt,sqlite_rt,watch_rt,process_rt}.rs`):** Added safe RAII `pub(crate) struct WorkerForeignGuard` (0 new `unsafe` sites; delegates to `enter_worker_foreign()` / `exit_worker_foreign()` and acts as a no-op outside Finch worker threads) and held it strictly across `os_impl::perform_http_exchange` (`libcurl`), `os_impl::{open_db,close_db,query_db}` (`libsqlite3`), `os_impl::poll_watch_paths` (`kqueue`/`inotify`), `os_impl::run_spec`, and blocking `os_impl::child_io` operations (`write_stdin`, pipe reads, `wait`, and `reap/close`), releasing the guard before allocating Finch return handles or reacquiring permits while holding internal battery mutexes. `sysmon` now hands off blocked workers to spare workers (`max_spare_workers = cpus * 4`) so concurrent HTTP/SQLite/watch/process calls overlap across all cores while preserving `available_permits + in_use_permits == total_permits`.
- **Regression tests:** Added `try_wake_unnotified_coalesces_duplicate_signals`, `tight_spawn_burst_wakes_all_workers_without_spurious_spares`, `worker_foreign_guard_triggers_sysmon_handoff`, and outside-worker `WorkerForeignGuard::enter()` coverage in `crates/finch-rt/src/sched/worker.rs`.

---

## 3.5. TBB Runtime Engine Verification (`kani_proofs/tbb_engine.rs`)

All **192** non-test `unsafe` sites introduced by the TBB-inspired runtime engine (`arc/rt_handle.rs`, `sync/monitor.rs`, `scope/pool.rs`, `scope/race.rs`, `scope/cancellation.rs` C-ABI shims, `collections/array_par.rs`, and `stream/{mod,elem_box,thunk,pipe,lazy,par_stage,merge_buf,worklist}.rs`) carry `// SAFETY:` invariants and `// KANI: proof_<name>` tags verified mechanically by `cargo test -p finch-rt --test unsafe_kani_coverage`.

### Kani Bounded Model-Checking Results (Kani 0.68.0 / CBMC 6.11.0)

Command: `cargo kani -Z unstable-options -Z stubbing --ignore-global-asm -p finch-rt --harness <name>`.

| Harness | Target Module(s) | Result | CBMC Time | Notes / Key Invariants |
| :--- | :--- | :---: | :---: | :--- |
| `proof_rt_handle_payload_roundtrip` | `arc/rt_handle.rs` | PASS | 4.98s | `read_payload_word` / `write_payload_word` round-trip, `destroy_boxed` at-most-once + null-clearing, `new_handle` / `handle_ref` / `OwnedHandle` refcount conservation & foreign `TypeDesc` rejection |
| `proof_stream_elem_box_kernels` | `stream/elem_box.rs` | PASS | 8.25s | exact copy of the bytes, one retain or release per claim, `elem_promote` conservation, inline/heap POD round-trip, `fits_inline` / `ops_layout_ok` |
| `proof_stream_thunk_env_claims` | `stream/thunk.rs` | PASS | 51.08s | `Closure::capture` null-fn rejection, env retain/promote & per-call consumption, arg move without double-release (`unwind(2)`) |
| `proof_pool_slot_quota_and_sibling_decision` | `scope/pool.rs` | PASS | 2.73s | `slot_claim_step` CAS bound, acquire/release/hand-off `active == holders <= limit`, `sibling_decision` deadlock freedom, `rt_pool_limit` null/foreign guards |
| `proof_stream_cursor_lifecycle` | `stream/mod.rs` | PASS | 3.38s | `rt_stream_cursor_next` / `rt_stream_cursor_close` null handle rejection (`has_item == 0`, `CallStatus::Ok`); opened `Scope`+`Mutex` cursor lifecycle checked in Miri |
| `proof_stream_wrong_handle_traps` | `stream/mod.rs` | PASS | 1.68s | An object of another kind stops `source_of`, `rt_stream_cursor_next` and `rt_stream_cursor_close` before its count or payload is used. A child process checks the message |
| `proof_stream_pipe_and_array_builder` | `stream/pipe.rs` | PASS | 0.10s | Empty `ArrayBuilder` finish-to-null & drop conservation (non-empty/cyclic paths reach `Once`-gated `ensure_array_free_hooks_registered` and run in Miri) |
| `proof_stream_lazy_sources` | `stream/lazy.rs` | PASS | 0.35s | `range_step` bounds & overflow freedom (including `i64::MAX`), `batch_full` boundary, null `ArraySource::retain` |
| `proof_stream_par_stage_sizing` | `stream/par_stage.rs` | PASS | 0.27s | `stage_sizing` `workers >= 1` / `max_in_flight >= 1` precedence without overflow, `finish_reduce` write / null-release / cancel handling |
| `proof_stream_merge_rotation` | `stream/merge_buf.rs` | PASS | 12.16s | `next_ready` totality, cyclic wrap fairness (no head-of-line blocking; caught & fixed `(start + k) % n` overflow) |
| `proof_worklist_dedup_and_termination` | `stream/worklist.rs` | PASS | 0.28s | `shard_of` totality `< 32`, `worklist_finished` quiescence, bounded seed+push termination without underflow |
| `proof_array_par_grain_and_cursor` | `collections/array_par.rs` | PASS | 1.10s | `auto_grain >= 1`, `chunk_range` disjoint gap-free partition of `0..len`, `helper_count < workers.max(1)` |
| `proof_array_shares_divide_exactly` | `collections/array_par/shares.rs` | PASS | 0.1s | Both changes of a worker's word, for all `next <= end`: the first item leaves, or the larger half does, and no item is lost or doubled |
| `proof_tasks_par_race_winner` | `scope/race.rs` | PASS | 0.07s | `race_claim` CAS: at most one caller wins across bounded sequences |
| `proof_cancellation_c_abi_shims` | `scope/cancellation.rs` | PASS | 0.01s | `with_cancellation_code` precedence (ancestor > completed > handle-cancelled); live handle shims checked in Miri |

**Total:** **13 / 13 PASS** (0 failures, ~84.8s combined CBMC time).

> **Kani 0.68 toolchain note:** On `nightly-2026-08-21`, Kani 0.68 ICEs (`kani-compiler/src/intrinsics.rs:243`) on any harness that statically reaches `std::sync::Once` (`OnceLock`, `LazyLock`, or `HashSet`/`RandomState` initialization) — this is pre-existing and reproduces on clean `HEAD` with `proof_arc_real_local_shared_lifecycle_zero_leak`. Harnesses therefore stub `destroy_object_iterative` -> `destroy_object_hooks_and_free`, `record_suspect_current` -> no-op, and `rt_make_shared` -> `flip_unbuffered_header_to_shared` (plus `array_new_cyclic` on the empty `ArrayBuilder` harness where `cyclic == false`), using the real production TLS-free kernels. Paths that statically reach `scheduler_hooks()` (`LazyLock`), `Scope`, `std::sync::Mutex`, `Arc<dyn Source>`, or `Once`-gated `ensure_array_free_hooks_registered` run as concrete multi-case lifecycle checks in `run_smoke_proofs()` under native `cargo test` and Miri with the unstubbed runtime.

### Miri Results (Stacked Borrows & Tree Borrows)

Flags: `-Zmiri-strict-provenance -Zmiri-symbolic-alignment-check -Zmiri-preemption-rate=0.05` (plus `-Zmiri-tree-borrows` for Tree Borrows), `--no-default-features --features kani-check --lib --ignore-rust-version`.

- **Stacked Borrows:** `16 passed; 0 failed` across `arc::rt_handle`, `collections::array_par`, `scope::pool`, `scope::race`, `stream::`, `sync::monitor::tests::wait_until_sees_update_from_other_thread`, and `kani_proofs::smoke_tests::kani_check_rt_smoke_proofs_pass` (0 UB, 0 leaks).
- **Tree Borrows:** `16 passed; 0 failed` across the same suite (0 UB, 0 leaks).
- **Caught during Miri audit:**
  1. `sync::monitor::tests::wait_until_times_out` spawns the default fallback timer thread via `scheduler_hooks().schedule_timer`, which outlives the test process under Miri (`main thread terminated without waiting for all remaining threads`); skipped with `--skip wait_until_times_out` (flagged to `@tbb-rt-engine` for `#[cfg_attr(miri, ignore)]`).
  2. `lifecycle_stream_cursor` initially captured `out` by shared reference inside a closure while mutating it through a raw pointer; caught by Miri SB+TB and fixed by moving `out` inside the closure.
  3. `stream/merge_buf.rs::next_ready` originally computed `(start + k) % n` (overflow when `start` is near `usize::MAX`); caught during harness authoring and fixed to `(start % n + k) % n`.

---

## 4. Crate-by-Crate Verification Ledger

| Crate | `#[cfg_attr(kani, kani::proof)]` Harnesses | Real CBMC (`cargo kani`) in Gate | Miri Stacked / Tree Borrows | Notes |
| :--- | :---: | :---: | :---: | :--- |
| `finch-abi` | **9** | **9 / 9 PASS** | Stacked + Tree PASS | 3-bit tags, `RcMode`, `BufferHeader`, `OutcomeHeader`, `ExistentialBox`, `WitnessTable` |
| `finch-rt` | **224** (25 Slice A + 36 Slice B + 8 `batteries_crypto_regex` + 7 `batteries_sys` + 5 `uring` + 143 `mega_*`) | **81 / 81 PASS** (100% of `unsafe` sites) | Stacked + Tree PASS | 1,330/1,330 `unsafe` sites tagged; `batteries_sys_test` in Miri; 4-layer AArch64 `asm_verify_arm64` (macOS Mach-O & Linux ELF: 2,893 CBMC checks, 40/40 live opcodes, 20-reg clobber test); `uring` (590 CBMC checks); 149/149 Linux arm64 tests pass with live `io_uring` |
| `finch-diagnostics` | **3** | **1 / 1 PASS** (pure span kernel) | Stacked PASS | Caught & fixed real `Span::merge` dummy commutativity bug |
| `finch-syntax` | **57** | `kani-check` + Miri smoke | Stacked PASS | Caught & fixed multiline interpolated span overlap & multibyte `E0005` UTF-8 boundary |
| `finch-fmt` | **40** | `kani-check` + Miri smoke | Stacked PASS | Scanner losslessness, formatter idempotence, token-stream equivalence |
| `finch-lint` | **7** | `kani-check` smoke | — | Suppression parser & `L0001..=L0009` rule invariants; zero `unsafe`, zero panics |
| `finch-sema` | **60** | `kani-check` smoke | — | Type algebra, labels, `Send`/cycle lattice, `sending`, definite init, `onExit` (cycle-guarded `ty_has_drop`), trait disambiguation, exhaustiveness, summary invalidation |
| `finch-mir` | **36** | `kani-check` + Miri smoke | Stacked PASS | CFG/RPO, ARC install-before-release, module-`let` `MakeShared`, `sending` zeroing, SROA, 3-exit calls |
| `finch-codegen` | **4** | **1 / 1 PASS** (`align_up` kernel) | — | Alignment, multi-field struct, tagged enum, 3-exit `OutcomeHeader` layouts; fixed Linux `ETXTBSY` staging race |
| `finch-bindgen` | **4** | **2 / 2 PASS** (FFI slice & `free_buf` guards) | Stacked + Tree PASS (`miri_ffi_shims`) | Hardened generated `unsafe extern "C"` shims against null/overflow/misalignment |
| `finch-lsp` | **7** | `kani-check` + Miri smoke | Stacked PASS | Caught & fixed lone-`\r` UTF-16 divergence, RFC 8089 `file:/` URI safety, standalone/manifest discovery invariants, local ref/write & parser doc bugs; 0 diagnostics across all 66 `.finch` files under `examples/**` and `stdlib/**` |
| `finch-pkg` | **26** | `kani-check` smoke | — | Caught & fixed `compute_topo_order` unknown-root / dangling-edge bug |
| `finchc` | **18** | `kani-check` smoke | — | `doctest` fence/hidden-line unwrapper, CLI totality |
| **Total** | **495** | **94 / 94 CBMC PASS** | **All suites 0 UB / 0 leaks** | **13 / 13 crates compile-checked & Clippy-clean under `--features kani-check`** |

---

## 5. Reproducing Every Check Locally

Run the complete workspace verification suite from the repository root:

```sh
# 1. Formatting, Clippy (zero panics/unwraps/expects), and full workspace tests
#    (includes unsafe_kani_coverage + user_book_doctests across all 36 guide chapters / 238 Finch blocks)
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace

# 2. Full 5-stage unsafe verification gate:
#    Stage 1: Native tests + 100% finch-rt unsafe_kani_coverage + all 13 crates kani-check Clippy/smoke
#    Stage 2: macOS arm64 nm + otool -tv disassembly + live 40-insn opcode check + 20-reg clobber test
#    Stage 3: Miri Stacked Borrows (strict provenance + symbolic alignment + preemption)
#    Stage 4: Miri Tree Borrows (strict provenance + symbolic alignment + preemption)
#    Stage 5: Real cargo kani (CBMC 6.11.0) across ABI, all 80 finch-rt unsafe harnesses, and pure kernels
./scripts/verify-unsafe.sh

# 3. Linux arm64 (`aarch64-unknown-linux-gnu`) + live `io_uring` verification via Colima Docker
#    (builds finch-linux-arm64:dev, probes seccomp for io_uring_setup, runs clippy, workspace tests,
#     ELF binary inspection, and live web_archiver crawl)
./scripts/test-linux-arm64-colima.sh

# 4. Run individual Kani harnesses directly with CBMC
cargo kani -p finch-abi
cargo kani -p finch-rt --harness 'kani_proofs::sched::proof_asm_'
cargo kani -p finch-rt --no-default-features --harness 'kani_proofs::uring::'
cargo kani -p finch-diagnostics --harness proof_span_new_len_and_merge_invariants
```
