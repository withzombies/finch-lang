# Finch compiler review and native stress tests

The most costly duplication was making the same decision twice. The checker
knew which implementation to call, which arguments were defaults and which
values moved to another task. Later passes sometimes tried to recover those
facts from a name, a return type or the surrounding instructions. Those
guesses worked on small examples. They failed when two types shared a name
or a caller used a result in a different order.

The [stress programs](../stress/README.md) exercise those boundaries in
native Finch. The list below is ordered by the consequences of a mistake.
Use the [single-case replay commands](../stress/README.md#replay-one-case)
when a failure names a program. The [measurements](#measurements) cover
compilation, editor work and generated code separately.

For an everyday example, building and linking the [web archiver](../examples/web_archiver)
took 0.70 seconds on this machine, down from 1.28 seconds.
Its editor replay took 34% less time and still reported the deliberate
error on the right edit. The largest improvements came from eliminating
repeated work. The [comparison tables](#web-archiver-and-editor) also show
where the changes made little difference.

## 1. Preserve the meaning of a checked program

**A valid program could crash or call the wrong method.** Returning a
concrete value where the caller expected `any Scored` could leave the
caller reading an unboxed value as a trait object. Narrowing or reordering
`any First & Second` could dispatch both methods through the same slot.
The [checker](../crates/finch-sema/src/infer.rs) now inserts the conversion
at the value boundary. [Witness lowering](../crates/finch-mir/src/lower_hir/witness.rs)
keeps each requirement with its table slot. The [erasure test](../stress/trait_erasure.finch)
checks answers and uses a weak observer to catch a retained receiver.

**Keep type arguments on the right declaration.** In
`Packet<Indoor>.pair(outdoor)`, the argument identifies the other sensor.
The integer result says nothing about the receiver. The typed call now
carries `Indoor` separately from the method's inferred `Outdoor`.
[Trait dispatch](../stress/trait_dispatch.finch) reverses the two and
expects 713 and 1307. A saved method also keeps the receiver's type and
constraints. Two bound methods can share generated code while capturing
different values. Actor adapters additionally preserve the call site for
deadlock diagnostics.

**Treat names as display text.** The
[multi-module test](../crates/finchc/tests/multi_module_specialization.rs)
prices two different types named `Item` with identical layouts. Previously
they could produce the same linker symbol. Specializations use declaration
and type identities internally, and [symbol assignment](../crates/finch-mir/src/lower_hir/monomorphize.rs)
disambiguates collisions. Builtins have a [shared declaration list](../crates/finch-abi/src/builtins.rs),
generated from the runtime's functions.
A missing body, invalid witness or unknown builtin produces a compiler
diagnostic instead of silently returning a zero value.

**One more wrapper could crash a program.** Give an array cursor to a
generic adapter that forwards `iter() -> S.Iter`. Sixteen adapters worked.
At seventeen, a depth cutoff left the associated type unresolved and the
caller reserved a `Void` slot for a cursor. Reading the cursor crashed.
[Type lowering](../crates/finch-mir/src/lower_hir/types.rs) now tracks the
actual projections being expanded. A cycle or unresolved layout stops the
build. The [iterator test](../stress/iterator_resume.finch) advances the
same position through twenty adapters, a bookmark and the original cursor.
A [second test](../crates/finchc/tests/expression_ownership.rs) stores the
result of twenty-four forwarding calls inside a generic value.

The verifier also checks the next assignment. A `Void` temporary cannot
be read as a cursor even if the bad call escaped detection. The
[Kani proof](../crates/finch-mir/src/kani_proofs.rs) checks the production
type comparison for arbitrary pairs of class IDs and both directions of
the `Void` mismatch. A second proof checks the [cursor optimizer](../crates/finch-mir/src/passes/cursor_sroa.rs)
on an indirect call with one argument. The cursor can appear in the
argument, destination or callee. Ignoring the return value still allows
the callee to retain the cursor. Passing just a field can leave the
cursor local. The native tests exercise the type resolver, lowering and
actual cursor position across depths 0, 1, 15, 16, 17, 18 and 24.

Two independent checks protect the call boundary. The
[MIR verifier](../crates/finch-mir/src/verify.rs) checks the result slot
against the function signature. A [backend test](../crates/finch-codegen/tests/clif_snapshots.rs)
constructs calls that explicitly discard a 40-byte tuple. Previously
the backend reserved only eight bytes in that case. It now reserves the
whole result for direct calls, static witnesses, closures and function
pointers. Ordinary Finch expressions in the test programs already used
a temporary for discarded results.

**A child must receive everything it will read.** A `par let` child
expects a scope followed by its captured values. The parent used to skip
a missing capture when packing those values. The child still read the
slot. The [negative tests](../crates/finch-mir/tests/lower_hir_tests.rs)
start with a valid lowered program and remove, add or change a capture.
Verification now checks the list against the child signature. The
[backend](../crates/finch-codegen/src/lower/term/tasks.rs) also checks the count
against the actual slot layout before writing it. This failure required
manually editing the intermediate code in the test.

## 2. Keep transfer, sharing and cleanup distinct

| Failure | Change | Regression |
| --- | --- | --- |
| Reusing a callback after spawning a task could release the caller's capture. | Record the handoff on the call itself. [ARC](../crates/finch-mir/src/passes/arc_elaborate.rs) distinguishes copies from transfers and retires aliases on the affected path. | [Closures and services](../stress/closure_reuse.finch) |
| A wrapper could reject a safe callback or hide a mutable capture. | [Callback analysis](../crates/finch-sema/src/closures) follows resolved calls, possible assignments, and returned captures. A local cursor can supply shareable elements. Reduction also checks what the next iteration receives. | [Accepted and rejected programs](../crates/finch-sema/tests/closures_isolation_exit_meta.rs) |
| A loop could fail verification when it reassigned a value returned by a child. | [MIR verification](../crates/finch-mir/src/verify.rs) tracks whether this child has been joined separately from whether the slot owns a previous value. Resetting the join flag never frees an object. | [Parcel handoff](../stress/parcel_handoff.finch) and [verifier tests](../crates/finch-mir/tests/verifier_dataflow.rs) |
| A cancelled actor could wait forever for a nested child queued behind that actor. | [Scope draining](../crates/finch-rt/src/scope/scope.rs) forwards cancellation into nested scopes while cleanup remains mandatory. The [wait graph](../crates/finch-rt/src/sync/actor/waits.rs) accounts for children that can still fail and break a wait. | [Actor cancellation, successful siblings and genuine deadlocks](../crates/finchc/tests/actor_cancel_cycles.rs) |
| A slow consumer could let a merged stream pull two items from one source. | A [producer](../crates/finch-rt/src/stream/merge_buf.rs) waits after publishing. Taking an item wakes its producer. | [Eight and 128 sources, early exit and error cleanup](../stress/stream_drain.finch) |

The [actor registry](../crates/finch-rt/src/sync/actor/registry.rs) separates
uncontended turns across 64 locks. An actor with waiting callers still uses
the bounded FIFO mailbox and wait graph. The [withdrawal test](../stress/actor_withdraw.finch)
keeps a separate ledger of tickets, so a lost request cannot be hidden by a
duplicate request. The [actor cycle test](../stress/actor_cycles.finch)
keeps a ring of actors alive while an unreachable ring still points to it.
It checks both that the unreachable group is released and that the surviving
actors can still answer calls.

**A worker quota can change which task runs next.** The
[TCP handoff](../stress/socket_handoff.finch) starts three readers, cancels
one and checks that its cleanup has finished before writing a single byte.
The two remaining readers must get different bytes. The parent then reads
a marker on the same connection. An early version of the test used a
two-slot pool and stalled before the write. The parent was waiting for
a [free slot](../guide/src/stdlib/tasks.md#shared-worker-pools-taskspool--taskswithpool)
to launch the third reader. The test now compares a dedicated three-slot
pool with an unlimited one. It checks the observable result in either
read order. Cancellation can arrive just before or during the actual read.

**An unused result can still own something.** In the
[parcel test](../stress/parcel_handoff.finch) each eighth hop creates a
receipt. The caller skips every other receipt with `continue`. Each must
be released before the next loop body begins. [Lexical lifetime tests](../stress/scope_exits.finch)
also use weak references to observe the end of each binding's lifetime,
including objects that have no custom cleanup. The verifier independently
checks that cleanup and storage lifetimes agree.

**Cleanup depends on the actual type.** A `Drop` implementation for
`Ticket<Int>` previously ran for `Ticket<String>` too. The compiler now
checks the receiver, trait bounds and associated-type equalities before
wiring up a hook. [Storage analysis](../crates/finch-sema/src/isolation/storage.rs)
follows strong fields and enum payloads. A weak link or an unused generic
argument cannot by itself keep an object alive. An exit action can read an
array's count, but clearing it needs evidence that the write cannot trigger
an unbounded number of hooks. The same rule applies to a linked list and
to a callback that owns the list. In one test program, assigning a single
function value released all 256 tickets in a chain. The
[local analysis](../crates/finch-sema/src/exit_check/locals.rs) follows
immutable aliases and checks every write, so storing a known plain
function in an optional still works.

**Rebuild the compiler and runtime together.** The internal service ABI
changed. The [runtime](../crates/finch-rt/src/sync/service/typed.rs) now
receives the operations for the actual state, result and error payloads.
[Startup and shutdown](../stress/service_lifecycle.finch) and
[cancellation](../stress/service_cancel.finch) check who owns the last
reference on each path. A stale static runtime archive can invalidate a
native test, so the [test helper](../crates/finchc/tests/common/mod.rs)
asks Cargo to check the matching archive before linking.

**Starting a service is also a handoff.** The compiler used to check the
callback in `ledger.call(increment)` but skip the factory in
`scope.serve(ledger, make)`. The latter borrows two handles before passing
the factory to the owner. One [description of the arguments](../crates/finch-mir/src/ir/term.rs)
now tells ARC, lowering and verification which values leave the task.
The [regression test](../crates/finch-mir/tests/lower_hir_tests.rs)
removes the instruction that drains pending cycle candidates and checks
that the verifier points to the factory. The [Finch program](../stress/closure_reuse.finch)
uses the same factory for a successful start and a rejected duplicate,
then builds a fresh local ledger after thousands of service calls.

**A wake can arrive just before cancellation.** Suppose a full mailbox
has two callers waiting for a slot. The owner takes one item and wakes the
first caller. If that caller is cancelled before admission, someone must
wake the second. The [Finch workload](../stress/service_mailbox.finch)
races a reader against 192 writers. The [runtime test](../crates/finch-rt/src/sync/service/tests.rs)
controls the order precisely. It waits for both registrations, then holds
the mailbox lock across the wake and cancellation. Removing the handoff
in a temporary build made this test fail even with no other traffic.

## 3. Remove work that grows with the wrong input

* A call needs a signature. The [declaration collector](../crates/finch-sema/src/collect.rs)
  keeps function bodies separately, so 1,000 calls no longer copy a large
  callee body 1,000 times.
* Checking default arguments used to enumerate possible label sequences.
  [Label resolution](../crates/finch-sema/src/resolve/labels.rs) reuses
  equivalent suffixes and records which arguments were supplied. The
  generated stress program exercises two overloads with 128 defaults.
* [Shared graph traversal](../crates/finch-sema/src/graph.rs) and dependency
  worklists restrict repeated analysis to affected callers. Differential
  tests compare results and diagnostic locations against a full scan.
* A [scope](../crates/finch-rt/src/scope/scope.rs) appends one slot per
  child. Starting, completing and joining the last child used to search
  all earlier slots under the lock. Its one-based ID now selects the slot
  directly with a bounds check. The [fan-out test](../stress/scope_fanout.finch)
  keeps at most 64 jobs outstanding while admitting 16,384 jobs. Running
  the same jobs in smaller batches separates the cost of a long child list
  from the cost of scheduling each job.
* [One native backend](../crates/finchc/src/backend.rs) and
  [one MIR pass order](../crates/finch-mir/src/passes/mod.rs) cover scripts,
  packages and tests. The last pass produces verified MIR. [Code generation](../crates/finch-codegen/src/lib.rs)
  reuses that verification while the module stays immutable. It checks
  raw MIR on entry. The [Cranelift emitter](../crates/finch-codegen/src/lower/emit.rs)
  formats IR only for a requested dump or for diagnostics.
* Several array operations used independent copies of an index loop.
  [Shared lowering](../crates/finch-mir/src/lower_hir/builtins/collections.rs) preserves
  the input snapshot, short-circuit exits, cancellation checks and cleanup.
* [Assignment lowering](../crates/finch-mir/src/lower_hir/assignment.rs)
  evaluates the receiver and indices once. For `table[i][j] = update()`,
  an update to another cell made by `update()` must survive. Writing back
  from the innermost row out preserves these changes. The
  [nested update](../stress/nested_updates.finch) and
  [indexed write](../stress/indexed_writes.finch) tests also keep earlier
  versions alive to exercise copy-on-write. A shared counter records the
  order of the receiver, row, column and right-hand side. Skipping,
  repeating or swapping the index operations triggered failures in both
  builds even when both indices had the same numeric value.
* [Stable merge sort](../crates/finch-mir/src/lower_hir/builtins/sort.rs)
  replaces quadratic insertion work on large reversed inputs. The
  [sorting test](../stress/sorting.finch) checks comparison counts, tie
  order, Unicode graphemes and cleanup on cancellation. An independent
  bucket walk supplies the expected job order. Sorting 2,048 reversed integers
  required 2,096,128 predicate calls before the change and 11,265 after.
  Already sorted input needed 2,047 comparisons in both builds.

## 4. Make each rule live in one place

Across the Rust crates, the `src/` trees shrank by 2,600 lines and the
`tests/` trees grew by 8,043 lines during this review. This comparison
uses the working tree at the start of the review. The source count includes
inline tests and proof code. The separate Finch programs in `stress/`
are outside both counts.

* [Builtin declarations](../crates/finch-sema/src/collect) describe a
  signature and its owner. [Registration](../crates/finch-sema/src/collect/seed/builtin.rs)
  installs names, labels, receiver types and callback metadata together.
  Comparing the old and new declaration inventories found identical
  signatures, ownership and effect summaries. The collector and all of
  its submodules together shrank from 9,948 lines to 8,439.
* Optional chaining becomes an ordinary conditional binding in the
  checked representation. The receiver runs once. Only the branch with
  a value evaluates the arguments. This removed separate visitors
  for optional method, field and tuple access. A
  [callback regression](../crates/finch-sema/tests/closures_isolation_exit_meta.rs)
  checks both arms of `pair?.0 ?? fallback` before allowing task sharing.
* [Generic substitution](../crates/finch-sema/src/ty.rs), associated-type
  resolution and layout normalization share one traversal over the direct
  children of a type. It preserves tuple labels and function ownership
  annotations. Lowering indexes implementations by trait and uses the full
  method key, including the labels of prelude methods such as `cursor(in:)`.
* A [codec call](../crates/finch-mir/src/lower_hir/codecs.rs) keeps the
  checked type arguments. The compiler no longer guesses them from a
  nested return type. Handwritten codecs, synthesized records and
  [cancellation during a codec call](../stress/codec_cancel.finch) exercise
  the same resource ownership rules.

## 5. Check behavior at the edges of the language

* A cached build could keep printing 63 after an indirect Rust dependency
  changed the expected result to 84. The [package cache](../crates/finch-pkg/src/linker/fingerprint.rs)
  uses the source snapshot consumed by the compiler. Cargo checks local
  Rust dependencies and the cache compares the resulting wrapper bytes.
* An ordinary narrowing integer conversion could silently discard high
  bits. [Numeric lowering](../crates/finch-mir/src/lower_hir/numeric.rs)
  now follows the [integer conversion rules](../guide/src/stdlib/primitives-and-math.md).
  For 300, `UInt8(300)` traps, `UInt8(exactly: 300)` returns `nil` and
  `UInt8(truncatingIfNeeded: 300)` returns 44.
  [Native tests](../crates/finchc/tests/numeric_conversions.rs)
  compare 1,292 results to independent Rust calculations and exercise
  expected traps in subprocesses.
* The [ledger import](../stress/ledger_import.finch) splits an encoded
  price across a chunk boundary. It exposed a reader that consumed the
  prefix of a truncated varint. The [byte reader](../stdlib/bytes/bytes.finch)
  now commits only complete numbers, reads a Float32 in four bytes and
  accepts the same UTF-8 C strings its writer emits. The
  [writer rejects embedded zeros](../guide/src/stdlib/binary-and-bignum.md).
  Invalid UTF-8 leaves the reader in place so the caller can still read
  the raw bytes.
* Equal-looking enum cases from different types must keep their own tags
  and payloads. The compiler uses the declarations of prelude enums as
  well as user enums. [Synthesized codecs](../guide/src/json-and-rust-interop.md#enum-cases-on-the-wire)
  put the payload in a nested record. For example,
  `Delivery.delayed(minutes: 15, reason: nil)` becomes
  `{"case":"delayed","data":{"minutes":15,"reason":null}}`. The
  [codec test](../stress/codec_records.finch) checks nested records and
  malformed inputs.
* [Custom comparisons](../stress/comparisons.finch) rank distinct tickets
  with equal priority as ties. Both generic code and direct calls must use
  the selected `Equatable` and `Comparable` implementations. The
  [default sort](../guide/src/strings-and-collections.md) preserves the
  input order of ties and places floating-point NaNs last.

## Measurements

The [benchmark driver](../scripts/bench-finch.py) compares two release
builds on the same machine. It warms both programs and alternates the
order. It compares native answers and editor diagnostics, checks compiler
status and verifies that each build produced a fresh executable. For MIR
dumps it checks the structure of each warmup dump and discards the output
of timed runs. The tables show nine timed runs per build. Peak memory is
the median of the peaks reported by `wait4`, which can include the linker.

### Web archiver and editor

These measurements use an Apple M5 Max running macOS on ARM64 and Rust
1.95.0 release builds of the tools. The compiler baseline is the start of
this review. Each compiler embeds its own standard library. The build uses
Finch’s default development profile, disables the build cache and links
the same runtime archive. The separate application tests check behavior.

The editor baseline predates the change to share analysis between the CLI
and language server. Each replay opens `crawler.finch`, inserts an unknown
name on revision four and removes it on revision five. Both servers must
report exactly one error on revision four and agree on all seven reports.

The time columns give median milliseconds with the median absolute
deviation (MAD) in parentheses. A ratio above 1 means the newer build
finished sooner. Ratios use the unrounded measurements. Small changes
near the observed variation may be noise.

| Workload | Before, ms (MAD) | After, ms (MAD) | Before / after | Peak MiB, before → after |
| --- | ---: | ---: | ---: | ---: |
| Web archiver, type check | 189.38 (0.79) | 127.58 (0.18) | 1.48× | 123.3 → 104.1 |
| Web archiver, dump MIR | 329.62 (1.32) | 203.48 (1.82) | 1.62× | 157.2 → 130.2 |
| Web archiver, build and link | 1,283.88 (3.97) | 704.02 (9.67) | 1.82× | 205.6 → 158.7 |
| Editor, open plus six changes | 1,355.74 (2.32) | 894.96 (2.59) | 1.51× | 337.3 → 299.8 |

The build saved about 580 ms and 47 MiB of peak memory. For another
round of editor work, start with [package reanalysis](../crates/finch-lsp/src/workspace/mod.rs).
The server caches snapshots for queries, but an edit still requests
analysis of the package. Measure how much time goes to unchanged files
before choosing what to reuse. Keep the error and recovery in the replay
to catch stale diagnostics.

### What grows expensive in the checker

Each row checks one generated Finch file with the build cache disabled.
These are deliberately awkward inputs. A 20-call optional chain exposes
repeat visits to the same receiver. The web archiver above is a better
guide to everyday compile times.

| Workload | Before, ms (MAD) | After, ms (MAD) | Before / after | Peak MiB, before → after |
| --- | ---: | ---: | ---: | ---: |
| 1,000 calls to a 600-line body | 53.84 (1.68) | 6.68 (0.20) | 8.06× | 13.3 → 11.5 |
| Two overloads, 15 default labels | 80.35 (1.04) | 4.08 (0.37) | 19.67× | 62.5 → 7.4 |
| 512 required labels, one default | 4.89 (0.23) | 4.68 (0.16) | 1.04× | 9.5 → 9.2 |
| 512 values carried around a loop | 4.95 (0.20) | 4.82 (0.09) | 1.03× | 9.8 → 9.2 |
| Callback forwarded through 640 helpers | 1,080.24 (8.80) | 11.13 (0.23) | 97.05× | 32.0 → 22.2 |
| 20 chained optional calls | 999.83 (1.81) | 4.15 (0.28) | 241.11× | 7.5 → 7.6 |
| 1,400 calls with no suspension | 40.89 (1.00) | 8.32 (0.18) | 4.92× | 15.5 → 15.5 |
| 200 calls ending in a sleep | 45.60 (1.32) | 6.18 (0.24) | 7.38× | 11.5 → 10.6 |

The optional chain and the forwarding helpers each used to take about a
second just to check. They now finish in 4 and 11 ms. The label tests
separate two costs. Fifteen labels with defaults produce many ways to
call a function. A fixed sequence of 512 required labels leaves little
choice. Only the first case shows a large gain.

### Scheduling and communication

Both sides of each row run the same optimized Finch code linked against
two runtimes. The timer includes process startup, scheduling, assertions
and shutdown. The crowded mailbox cases include the ledger and coordination
between callers, so their times describe an entire run.

The actor baseline is the original runtime. The scope baseline is the
runtime just before the child index changed. Both scope workloads use
the same job IDs, yield points and limit of 64 outstanding jobs. The
stream comparison uses two intermediate runtimes with the same bounded
queue and a matching compiler. It compares waking all producers with
waking only the producer whose item the consumer took.

| Workload | Before, ms (MAD) | After, ms (MAD) | Before / after |
| --- | ---: | ---: | ---: |
| 160,000 calls to one actor | 37.54 (1.04) | 28.09 (0.58) | 1.34× |
| 160,000 calls across eight actors | 241.80 (1.08) | 14.88 (2.79) | 16.25× |
| 24 waves of 320 callers | 373.51 (2.82) | 354.38 (6.38) | 1.05× |
| 1,536 cancelled callers and 1,536 survivors | 115.29 (2.55) | 116.15 (2.18) | 0.99× |
| 128 scopes with 128 children each | 275.96 (5.29) | 272.89 (5.25) | 1.01× |
| One scope with 16,384 children | 398.01 (4.55) | 277.41 (1.71) | 1.43× |
| 8,192 items from 128 streams | 4,031.01 (165.25) | 73.45 (0.95) | 54.88× |

The biggest gains came from letting independent actors proceed separately
and waking only the producer that could make progress. Reversing which
binary ran first and taking six more samples gave 257 to 22 ms for the
eight actors and 4,357 to 95 ms for the streams. The magnitude varies
with scheduling. One busy actor still takes turns in order.

Indexing children saved 121 ms when the same scope admitted all 16,384
jobs. With only 128 entries per scope, the difference was smaller than
the normal variation between runs.

**Cancellation remains worth profiling.** In 24 more runs per build the
workload went from 132 to 138 ms. Some callers may be cancelled before
they enter the queue. The [program](../stress/actor_withdraw.finch)
checks its progress counters after one-millisecond sleeps. In another
32 paired runs, the newer build was slower in 17 pairs, with medians of
117 and 118 ms. Replacing just the sleep with `tasks.yieldNow()` in a
temporary copy gave 60 and 59 ms. These runs measure polling, scheduling,
withdrawal and the ticket ledger together. Measure admission and withdrawal
separately before changing the mailbox queue.

### Generated collection code

The [collection program](../scripts/bench-collections.finch) uses the
compiler from just before the collection changes and the final compiler.
Both binaries use the same runtime. The append rows build and check 16,384
records. The row updates write 16,384 times while preserving an earlier
snapshot. Each sort has 2,048 elements. The ordered case repeats 128
times to make the cost of the fast path visible.

| Workload | Before, ms (MAD) | After, ms (MAD) | Before / after |
| --- | ---: | ---: | ---: |
| Append to a local array | 7.33 (0.27) | 7.34 (0.23) | 1.00× |
| Append to a class field | 274.20 (3.06) | 7.81 (0.29) | 35.10× |
| Append to a captured variable | 271.67 (3.14) | 8.02 (0.22) | 33.87× |
| Append inside the closure | 272.56 (1.72) | 7.68 (0.42) | 35.51× |
| Read a field before appending | 275.10 (2.09) | 8.00 (0.31) | 34.38× |
| Write and check 2,048 keys | 43.95 (0.66) | 7.71 (0.22) | 5.70× |
| Update a 16-element row | 7.33 (0.15) | 7.30 (0.16) | 1.00× |
| Update a 4,096-element row | 109.95 (2.51) | 7.58 (0.62) | 14.51× |
| Sort reversed integers | 62.12 (1.25) | 7.69 (0.43) | 8.08× |
| Sort reversed integers with a predicate | 71.48 (1.08) | 7.89 (0.33) | 9.06× |
| Sort ordered integers with a predicate 128 times | 13.51 (0.27) | 13.71 (0.24) | 0.99× |

Appending through a class field used to take 274 ms for work a local
array did in 7 ms. Both now finish in about 8 ms. A wide row also costs
about as much to update as a narrow one. Ordered input shows the limit
of the sort improvement. Its median rose by 0.20 ms over 128 sorts,
within the variation of either build.

### Repeat the comparison

Save a release build before making a change. Set `baseline` to a fresh
directory outside the repository in the shell that will run both builds.

```sh
baseline=$(mktemp -d)
cargo build --locked --release -p finchc -p finch-rt -p finch-lsp
cp target/release/finchc target/release/finch-lsp target/release/libfinch_rt.a "$baseline/"
```

After the change, rebuild the same tools and choose a comparison.

```sh
cargo build --locked --release -p finchc -p finch-rt -p finch-lsp
python3 scripts/bench-finch.py compiler "$baseline/finchc"
python3 scripts/bench-finch.py lsp "$baseline/finch-lsp"
python3 scripts/bench-finch.py collections "$baseline/finchc"
python3 scripts/bench-finch.py actors "$baseline/libfinch_rt.a"
python3 scripts/bench-finch.py scopes "$baseline/libfinch_rt.a"
python3 scripts/bench-finch.py streams "$baseline/libfinch_rt.a"
```

The collection comparison links both compilers' output to one runtime.
The runtime comparisons use one compiler and link two versions of the
runtime. The script sets `FINCH_ALLOW_OTHER_RUNTIME=1`, because a compiler
otherwise refuses a runtime from other sources. Only compare versions that
agree on the ABI used by that program.
Use `--compiler`, `--lsp` and `--runtime-lib` to select saved executables
or archives. The compiler benchmark checks that the web archiver links.
Its native behavior has a separate test suite.

## Verification

The workspace run passed 1,327 tests. The two ignored tests were the
heavy suite and the macOS leak scans. Both passed separately in release
mode. In addition, all 932 standard-library tests and all 19 web archiver
tests passed in both Finch build modes. The [archiver failure tests](../examples/web_archiver/check_failures.py)
also exercised a disconnected peer, oversized data and a file-size limit.
The guide ran 388 examples and skipped 25 marked examples.

### Run the same program on different machines

The [31 workloads](../stress/README.md#what-each-test-catches) include
30 programs written in Finch and one generated Finch program. Each
configuration runs the ordinary input once and the larger input three
times, in each build mode. Each program checks its own results, then
prints one summary line. The checks compare that line byte for byte with
the corresponding macOS run, independent of scheduling and elapsed time.

All 1,240 runs in this table passed. The Linux runs used cross-compiled
GNU executables in isolated Debian 12 guests with loopback networking.
The guest timings are excluded from the benchmarks.

| Platform | Execution | CPU counts | Ordinary runs | Heavy runs |
| --- | --- | --- | ---: | ---: |
| macOS ARM64 | Native | Host default | 62 | 186 |
| Linux ARM64 | Hardware virtualization | 1, 4, 8 | 186 | 558 |
| Linux x86-64 | QEMU emulation | 4 | 62 | 186 |

The runtime uses the available CPU count to set its
[worker limit](../crates/finch-rt/src/sched/sysmon.rs). A one-CPU run
can expose a task that needs a second worker just to make progress.

On macOS, 62 additional reference runs and 62 scans under `leaks --atExit`
gave the same answers and zero leaked bytes. These scans detect unreachable
allocations. The tests also use weak references and counters to check
when reachable objects should have been released.

### Look for intermittent failures

Ten workloads ran 50 times per build mode with two virtual CPUs and
again with eight on Linux ARM64. All 2,000 fresh processes matched their
expected answers. Each round shuffled the order of the programs.

* The actor tests collected cycles, filled a mailbox and cancelled callers.
* The service tests interrupted callbacks and withdrew writers.
* The remaining tests stressed scope fan-out, socket reads, cancellation
  boundaries, codec cleanup and merging streams.

Repeat a single case with `FINCH_STRESS_RUNS` as shown in the
[replay instructions](../stress/README.md#replay-one-case). Repetition
samples different schedules. The separate service test above forces the
precise order that exposed a missed wake.

### Check the runtime below the language boundary

The [unsafe verification script](../scripts/verify-unsafe.sh) passed
the ARM64 register-preservation and object disassembly checks. Miri ran
the selected tests under both Stacked Borrows and Tree Borrows, with
strict provenance, symbolic alignment and leak checking. This included
the forced mailbox handoff in both modes. The native tests cover system
I/O calls that Miri cannot execute.

Kani verified 144 harnesses. Of these, 120 exercise `finch-rt`, 9
cover the ABI, 5 cover semantic analysis and 2 check MIR cursor handling.
The remaining 8 cover the interpreter, code generation, the Rust task
scheduler, Rust bindings and diagnostics. Each proof covers the inputs,
assumptions and loop bounds of its harness. Native tests exercise larger
examples and operating-system interactions.

### What happens when Rust calls back on another thread

A Finch task passed a string and a handle to a Rust library. We needed
to know whether the worker owned the bytes, which thread actually ran
a blocking call and when it was safe for Finch to release the handle.

The [callback tests](../crates/finch-pkg/tests/rust_callbacks.rs) exposed
three gaps. The compiler rejected an exclusive transfer even when Rust
had checked the thread-safety contract. It emitted a direct call for a
method marked `blocking`. It also allowed an alias to be used after
a consuming Rust method took the object. The [type checker](../crates/finch-sema/src/ownership/rust_calls.rs)
now applies the method's ownership contract, and [native code generation](../crates/finch-codegen/src/lower/rust_bridge/dispatch.rs)
routes a blocking binding through the bounded pool. The return type
gets the same thread-safety check as the inputs.

[The runtime](../crates/finch-rt/src/ffi/bridge.rs) keeps the caller's
frame alive until the worker returns. One bounded proof checks how a
thunk reads and writes the record. A separate [scheduler test](../crates/finch-rt/tests/sched_and_io.rs)
cancels a running call, a queued call and one waiting for capacity.
All three publish their results exactly once before cancellation is
observed. The [stress packages](../stress/README.md#move-or-share-a-rust-callback-handle)
ran 1,000 sessions each in debug and release. All four macOS scans
reported zero leaked bytes. These cases pass owned messages between Rust
and Finch. A raw call from a foreign thread into a Finch closure remains
unsupported.

### Compare iterator behavior before and after optimization

A cursor can be well typed and still advance twice, or fail to advance
through an alias. [The checked MIR interpreter](../crates/finch-interp/src/lib.rs)
assigns every allocation an ID and gives aliases one position. It tracks
initialization, moves, releases, weak references and the active payload
of each enum. [Deliberately broken MIR](../crates/finch-interp/tests/checked_execution.rs)
tests these checks independently of the verifier.

Run `finchc interpret stress/iterator_resume.finch --compare --stats`.
The [workload](../stress/iterator_resume.finch) makes 20 nested generic
adapters share a cursor through early returns, loops and a saved bookmark.
The two versions and the native executable produced the same answers.

| Input | Pulls | Checksum | Cursor allocations, baseline → optimized |
| --- | ---: | ---: | ---: |
| Ordinary | 32,769 | 134,217,728 | 74 → 6 |
| Heavy | 2,097,153 | 549,755,813,888 | 74 → 6 |

The comparison checks output, exit status and where a failure occurred.
Different allocation counts are expected. [Native comparisons](../crates/finchc/tests/mir_interpreter.rs)
also check known answers so a mistake common to both MIR runs can still
fail a test. The interpreter stops on unsupported instructions. The
scheduler, foreign calls and unsafe Rust operations still need the
native, Kani and Miri suites.

### Verification commands

Run from the workspace root. [Stress testing Finch](../stress/README.md)
explains the inputs, failure messages and time limits.

```sh
cargo fmt --all -- --check
cargo test --locked --workspace
cargo test --locked -p finch-pkg --test rust_callbacks -- --include-ignored
cargo clippy --locked --workspace --all-targets -- -D warnings
./scripts/verify-unsafe.sh
cargo test --locked --release -p finchc --test stress -- --include-ignored --nocapture --test-threads=1
cargo build --locked --release -p finch-rt -p finchc -p finch-pkg
mdbook build
mdbook build guide
target/release/finch doctest guide/src --run
target/release/finchc doctest docs
```
