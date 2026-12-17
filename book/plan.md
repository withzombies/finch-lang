# Implementation plan

This plan collects acceptance tests for the language design. The
numbered milestones suggest one possible build order. They can move
as the design evolves. On **macOS arm64** (`aarch64-apple-darwin`),
the initial compiler (`finchc`), M:N runtime (`finch-rt`), standard
library (`stdlib/`), Rust import bridge (`finch-bindgen`), compile-fail
reject suite, and standalone native examples (`examples/`) are
implemented and verified by runnable automated tests; Linux arm64 and
Linux x86-64 ports (`epoll`), movable stacks, and comparative
performance measurements remain open.

The first proposed demonstrations are a native Finch executable, a
Rust import and a service that stays responsive on several workers
while a foreign call is stuck.
See the [comparisons](comparisons.md) for the failure cases behind
these tests.

## Exactly three supported platforms

| Order | Platform | Native object | Socket readiness |
| --- | --- | --- | --- |
| 1 | macOS arm64 | Mach-O | kqueue |
| 2 | Linux arm64 | ELF | epoll |
| 3 | Linux x86-64 | ELF | epoll |

Start on Apple silicon. Port the same small end-to-end test suite to
Linux arm64 before Linux x86-64. Reject unsupported OS and architecture
pairs before selecting the ISA or loading a Rust wrapper. Keep OS-specific
polling separate from CPU-specific context switching. Sharing an ISA
does not establish identical calling conventions. Require native execution
on each platform for stack switches, a Rust import, and scheduler recovery.
Choice of Linux libc and minimum OS versions remains open.

## 1. One native call, one Rust import

- [x] Create `finchc` and `finch-rt` with compatible Cranelift crates.
- [x] Check [the first program](compiler.md), including labels and their
  omission via `_`. Emit located diagnostics for wrong labels, arity,
  types, or missing returns. Verify and dump typed MIR.
- [x] Resolve `print(42)` without an import using the integer-only
  [prelude entry](compiler.md#define-the-small-language-first). Ensure
  a user function with different labels keeps its own implementation.
- [x] Emit and link a host object. Run it from a clean directory. Test
  output 42, exit status, checked and wrapping addition, and a missing
  runtime library.
- [x] Use the same link path for a scalar [Rust wrapper](interop.md).
  Expose one function from a two-function package. An attempt to call
  the other must fail before linking.

**Exit test.** A native executable calls a Rust dependency through a
Finch import. It needs neither Cargo nor the compiler at run time.

## 2. Make M:N the first runtime milestone

Use generated scalar functions as task entries. This avoids waiting
for user-defined classes, generics, ARC optimizations, or a full package
system. Protect runtime records with synchronization from the start.

- [x] Within this milestone, first park A inside nested native calls
  and let B wake it on the same worker. Check stack locals on resume.
- [x] Run many more tasks than workers on two workers. Test concurrent
  execution with a barrier requiring both workers to arrive. Verify
  each task has one executing owner and one terminal outcome.
- [x] Add fixed guarded stacks, synchronized local queues, a global queue,
  a poller, and loop polls. Steal eligible work. Keep stack migration
  off until it is proven safe. Initially steer new work without moving
  suspended stacks.
- [x] Exercise the [worker handoff](workers.md) with a native fixture that
  never returns during the progress check. Include a local backlog, an
  idle worker, a timer, and a ready socket. Run the truly nonreturning
  variant in a subprocess so the harness can end it safely.

**Exit test.** The backlog, timer, and socket progress before the foreign
call returns. A separate releasable fixture races return against handoff
and checks permit conservation. Stealing queued work cannot release a
resource held by the blocked call or complete its parent scope.
Cancel that scope during the releasable call. Verify the arguments
stay live until return and exactly one completion retires them.

## 3. Expose structured concurrency in Finch

Lower `par let` for scalar calls with shareable inputs and outputs.
Add first-read joins, lexical cancellation, masked drains, and
`withScope` for dynamic supervised work. Reject detached handles and
unverified captures. Test a child cancelled before it starts, a sibling
failure while the parent waits elsewhere, and an early return.

**Task capacity test.** Run [serveBatch](tasks.md#task-limits-and-runtime-exhaustion)
with a full gate. Expect `.err(.busy)` and zero starts. Free one permit,
process three items and expect `.ok(3)` with the permit restored.
Reject `?` on ordinary spawn. Close a scope between two spawns and
verify the first child drains and the second never starts. Separately
inject unrecoverable task storage failure in subprocesses for `par let`,
`scope.spawn` and merge startup. Require process failure without a
returned error, silent exhaustion or indefinite wait. Make no assertion
about cleanup in these fatal cases.

**Pending capture test.** Hold the [user fetch](parallel.md#capturing-a-pending-result)
until `doOtherWork()` signals progress. Call through two aliases and
read directly. Expect one join. Skip the read on a branch and repeat
without invoking the closure. Require cancellation and drain on exit
with no earlier join. Fail a propagated child before any read and
require immediate signalling. Return a closure, store one outside
the scope and forward one to another task through a helper. Hold the
fetch and verify each publication waits. Interrupt that wait and check
that no closure escapes. Reject a pending read in `onExit` and a
nonshareable resolved capture sent for sharing. Compare both optimization
modes and a separately compiled helper.

**Failure timing test.** Park one child on a socket and the parent on
that child's join. Make a second child declared with `?` fail. Assert
that the first child wakes for cancellation before any read of the
second binding. Hold cleanup open and verify the parent cannot leave
until both children finish. Repeat without `?` and verify the first child
stays active until the test supplies data.

**Competing failures test.** Force both signal orders in
[`checkout`](parallel.md#scope-exit-and-failure). Hold child cleanup
after its signal and let the parent propagate before child publication.
Expect `.outOfStock` when the child signals first and `.invalidCard`
when the parent signals first. Verify the second error remains diagnostic
only and both paths finish cleanup before return. Repeat with ancestor
cancellation during drain and require cancellation in both orders.
Reject propagation of an unmapped `PaymentError` in the parent.

**Interrupted parent test.** Run [`answer`](parallel.md#what-if-the-parent-is-waiting-elsewhere)
with the parent two calls deep on an idle socket. Fail the child before
registration, during the switch and after parking. Coalesce the wake
with readiness and inject a duplicate. Supply no bytes. Require the
helper to exit through cleanup exactly once, the parent to wait for
child cleanup and the caller to receive the lookup error and continue.
Repeat across an inner timeout and with a committed permit. Preserve
the permit through cleanup and return it once. Cancel the ancestor
during the drain and require cancellation to win. Without `?`, require
the read to wait for data. Reject a mismatched propagated error type
at the `?`.

Bring up the small native, import, and M:N milestones on the remaining
platforms in order. Keep the same scheduler invariants across ports.

## 4. Model application values and failures

Implement `let`, `var`, structs, identity classes, enums, exhaustive
matching, `T?`, `guard let`, `if let`, and `case let`. Check that
`(fetchUser()?).name` propagates a failure and reads the field only on
success. Reject `fetchUser()?.name` on a result and implicit wrapping of
a success return. Test [typed results](errors.md) with a store lookup,
concurrent batch, and Rust result import. Add UTF-8 strings, arrays,
ARC, and [resource classes](resources.md). Use atomic counts for any
heap object that may cross workers in the baseline.

**Optional chaining test.** Run [displayName](values.md#optional-chaining)
with no user, no nickname and the nickname `"Ada"`. Expect `"Guest"`,
`"Guest"` and `"Ada"`. Check that fields of type `String`, `String?`
and `String??` yield `String?`, `String?` and `String??` respectively.
Preserve `.some(nil)` in the last case. Skip a method and its argument
evaluation on an absent receiver. Reject assigning the chained nickname
directly to a `String`.

Test [struct updates](construction.md) by swapping two fields in one
`copy` call, keeping a snapshot across a nested update, and failing a
later argument after an earlier one acquired a string. Check that each
claim is released once. Reject writes to struct `self` and bypassing
a private constructor through public `copy`.

**Integer arithmetic test.** Exercise all four [overflow policies](everyday.md#integer-arithmetic)
for addition, subtraction and multiplication. Test both endpoints,
zero and ordinary values. For `Int`, try maximum plus one, minimum
minus one, minimum times −1 and minimum times two. Require checked
methods to return `nil` and saturation to give maximum, minimum,
maximum and minimum respectively. Verify exact in-range results,
including `.some(0)`. Run the byte count and brightness examples.
Reject implicit optional unwrapping and mixed operand types. Verify
each operand runs once. Compare folded and runtime results in both
build modes. Run ordinary runtime overflow traps in subprocesses
and verify wrapping keeps the low bits.

**Score bounds test.** Run the [report](request.md) with history 30
and samples 5 and 7. Expect 42. Check empty input, a million samples
at each extreme, and matching extreme history. Expect final magnitudes
of 1,000,001,000,000 for the extreme cases. Check that input validation
rejects excessive counts and out-of-range samples before spawning.
Force [parallel scores](closures.md#crossing-a-task-boundary) to arrive
in different orders. Require equal bounded sums. As a control outside
the example's domain, try all six permutations of maximum, 1 and −1.
Expect two checked folds to stop at `nil` and four to yield the maximum.
With saturation expect two results one below maximum and four at maximum.

**Public construction test.** Compile [`Point`](construction.md#exporting-a-plain-record)
and its client separately. Expect `4` then `8`. Rename `x` to `column`
at its single declaration. Accept `geometry.Point(column: 3, y: 4)`
and `start.copy(column: 5)` after updating the client. Reject the old
label in both calls. Remove `pub` from the struct and verify both
operations remain available only inside its module. Check that a
public class with public fields gains no public constructor or `copy`
through this rule.

**Validation test.** Run [`Interval.create`](construction.md#protecting-a-validated-value)
with valid and reversed bounds. Expect a readable interval and
`.err(.invalidRange)` respectively. Reject direct construction and
fieldwise `copy` in the client. Reject a sibling module's `impl geometry.Interval`
at the block header, including through an alias. Repeat with just
`width()` and just a static method. Accept `width()` in a second file
in `geometry` and separately as a client trait implementation using
the public bounds. Remove only the private initializer in `geometry`,
leaving the factory in place. Verify that both unchecked operations
now compile. Restore the initializer and verify both calls fail again.
Check that incremental and clean builds agree at each step.

**Private field test.** Compile [`Ticket`](construction.md#private-fields-and-explicit-initializers)
and a client separately. Construct with only `title:` and verify
format version 1 and revision 0 inside the module. Set revision to
7 there, return the ticket, change its title with `copy` in the
client and verify that both tickets still have revision 7. Reject
both private labels on either call from the client. Remove either
default. Accept construction inside the module with the required
field supplied and reject both client calls. Restore the default
and verify that both calls compile again. Check that a standalone
`pub init` is rejected.

**Immutable field test.** Compile [`RetrySettings`](construction.md#defaults-on-immutable-fields)
and a separate client without decoding support. Expect 3, 5, 5 and
7 from the four calls. Inspect MIR for one initialization of `retries`
per result. Accept replacement of `custom` and reject assignment to
`custom.retries`. Add a public no-argument initializer. Verify that
`RetrySettings()` still gives 3, the override and `copy` calls now fail,
and a second write to `retries` in the initializer is rejected.

**Definite initialization test.** Run both branches of
[`RetryPolicy`](construction.md#setting-a-private-let-once). For retry
2, expect `false` for interactive use and `true` otherwise. Reject a
missing branch, a read before assignment, an escaping partial `self`
and two writes to a `let`, including one at declaration. Test a
defaulted parameter with and without an argument. Repeat missing
initialization checks with a class, a `var` and an optional without
`= nil`. On cancellation, release initialized fields once and skip
the incomplete instance's `Drop`. Reject the old memberwise call and
fieldwise `copy` after an explicit initializer replaces synthesis.
Verify that `Port.parse` can still call the module-private
`Port(value:)` initializer.

**String equality test.** Run the [two-key comparison](comparisons.md#string-equality-and-character-boundaries)
with literals, concatenated values and decoded input. Expect distinct
keys for U+00E9 and U+0065 U+0301. Normalize both with `normalized(.nfc)`
and require one entry. Equal strings must hash equally with the same
seed. Round-trip the originals through a Rust wrapper and verify their
bytes. Reject invalid UTF-8 at decoding.

**String traversal test.** Run the [mixed text example](everyday.md#what-is-one-character).
Expect two clusters, six scalars and eighteen bytes. Require each
loop item to be a `String`. Joining the two items must reproduce the
input bytes. Verify that `prefix(1)` keeps the three-byte first cluster.
Test the chosen Unicode version's [grapheme boundary cases](https://www.unicode.org/reports/tr29/#Testing).
Measure traversal time and allocations for ASCII, long combining
sequences and joined emoji.

**Dictionary write test.** Run the [scores example](everyday.md#dictionary-writes-and-removal).
Match the three results against `.some(nil)`, `.none` and
`.some(.some(42))`. Insert `nil` directly into an empty optional-valued
dictionary and verify iteration visits the key once. Remove it twice
and expect no entries. Reject `nil` for an `Int` entry and reject
subscript assignment through the immutable snapshot.

**Set and Map test.** Verify on macOS arm64 (`stdlib/core/collections.finch`,
`finch-sema`, and `finchc`) that `Map<K, V>`, `Dictionary<K, V>`, and
`[K: V]` are interchangeable via `pub typealias Map<K, V> = Dictionary<K, V>`,
and exercise value-returning `inserting(_:forKey:)`, `removing(_:)`,
`merging(_:)`, `mapValues`, `filter`, `keys()`, and `values()`. Exercise
`Array.contains(_:)` separately from `Array.contains(where:)` with no
type-based overloading. Construct `Set.from([1, 2, 3])` and verify
non-mutating `inserting`, `removing`, `union`, `intersection`,
`subtracting`, `symmetricDifference`, `isSubset(of:)`, `isSuperset(of:)`,
and `isDisjoint(with:)`. **Reject** bare `let s = Set()` with no element
type context and **reject** `Set.from(42)` for expecting an array `[T]`.

**String slicing test.** Reject integer and integer-range subscripts
on `String`. Accept `text.utf8[0]` as `UInt8`. Check [byte slices](everyday.md#slicing-at-a-byte-offset)
at every offset in both spellings of `é`. Expect an empty string
for an empty range at the end and `nil` for an out-of-bounds range.
In the decomposed form, `0..<1` yields `e` and `0..<2` yields `nil`.
In the composed form, `0..<1` yields `nil` and `0..<2` yields `é`.

**Resource test.** Return a [struct holding a file](resources.md) through
`Result`. Copy it twice and read through the original. Verify one shared
position, valid aliases after a local exits, and one native close on
final release. Repeat after explicit close, failed acquisition of another
file, and cancellation. Check bounded cleanup and collector interaction
before enabling user-defined hooks.

**Everyday syntax test.** Accept a [constant default](everyday.md)
computed from literals and reject one that calls a runtime function.
Check raw and interpolated strings, tuple swaps, positional `.0`/`.1`
tuple indexing, bound methods, and attempts to write a computed property
without a setter.

**Newline continuation and whitespace operator test.** Verify in
`finch-syntax` that block-level newlines terminate statements so a
following `(expr)`, `[index]`, `-x`, or expression after bare `return`
starts a separate statement rather than continuing the previous line,
while newlines inside `(...)`/`[...]`/`\(...\)`, after trailing binary or
assignment operators, commas, `:`, `->`, or `=>`, or before leading `.`,
`?.`, or `where` (including across intervening `///` doc comments)
continue the expression. Accept optional `;` for one-liners, nestable
`/* ... */` block comments, and whitespace-disambiguated prefix `!flag`
vs attached postfix `opt!` and `call()?`. **Reject** `opt !` with
intervening whitespace as a postfix force-unwrap and **reject** an
unclosed nested block comment.

**Exit test.** Parse JSON into an enum. Verify missing cases, shadowing,
value snapshots, shared class identity, and balanced destruction for
acyclic fixtures. Assert release on normal return, failure, and cancellation.

## 5. Check isolation and abstraction

Implement named generic bounds, trait implementations, and
[inferred sharing](markers.md). Add explicit `sending` parameters, internal
queue handoff, and scoped data-owning mutexes. Check aliases across
branches and loops.
Use the [cyclic message](handoff.md) as a design test before enabling a
collector. Refuse unsafe aliasing even when collection is disabled.

**Incoming ownership test.** Use [`A ⇄ B → Buffer`](handoff.md#when-a-cycle-owns-the-buffer).
Keep the buffer type acyclic throughout. Send a private buffer without
a drain. Then drop both outside roots of the ring while retaining the
buffer. If the transfer relies on collecting the ring, require two
claims before the drain and only the outgoing claim at publication.
Force a pending release after the sweep and verify it completes first.
Drop the buffer immediately on receipt and run the sender's collector
again. Require one destruction and no later sender access. Reject a
live ring owner, an unproven incoming claim and a transfer relying on
a disabled collector. Remove the required drain in MIR and require
verifier rejection. Repeat with all-atomic counts and with local counts.

**Promotion experiment.** Compare [promotion](comparisons.md#promoting-a-graph-to-atomic-counts)
with all-atomic counts on a diamond graph. Keep an old alias in the
sender. Repeat with one edge reported by a wrapper descriptor. Check
destruction once per object and measure first and repeat publication
separately. Disable demotion for this measurement to isolate promotion.

**Last owner test.** Start with two claims. Pause the releasing task
immediately after its non-final atomic decrement. Run the [other owner](counts.md#check-on-demand)
through separate read, drop, retain and mutation cases. Resume the
releasing task even after destruction and verify no further access
through its old claim. Expect zero demotions on read, drop and retain.
For an eligible in-place update, require one transition from `Shared(1)`
to `Local(1)`. Check that the next local retain and release use plain
counts and that another publication restores atomic counting.
Share one array containing a string with a single owning slot. Reject
a runtime optimization that demotes the string through that shared slot.

**Buffer reuse experiment.** Run the [reader and writer](counts.md#one-reader-finishes-then-the-writer-appends)
with spare capacity and at capacity. Compare lazy demotion with always
copying and with reuse in atomic mode. Preserve the old buffer when a
snapshot, an active reader or a foreign borrow remains. Repeat with
`[String]`. Demote just the outer buffer, append a fresh local string
and republish. Verify the existing strings stay shared and the new
string becomes shared before publication. Measure bytes copied and
atomic operations separately.

**Empty enum test.** Accept [`enum Never {}`](values.md#never-has-no-cases)
and derive `Send`. Accept `.ok(42)` for `Result<Int, Never>`. Reject
`Never()`, a normal `return ()` from a function returning `Never`
and `.err(())` for `Result<Int, Never>`. Accept the same error payload
for `Result<Int, Void>`.

**Never-payload exhaustiveness test.** Verify in `finch-sema` and
`finchc` on macOS arm64 that `match` on `Result<Int, Never>` is
exhaustive with only `case let .ok(v) => v`, and `match` on
`StartupError<Never>` is exhaustive with only `case let .service(reason) => ...`,
omitting the transitively uninhabited `.err(Never)` and
`.initialization(Never)` variants. **Reject** an explicit `.err(_)` or
`.initialization(_)` arm on those types as unreachable (`E0310`), and
**reject** omitting `.err(_)` on `Result<Int, Void>` as non-exhaustive
(`E0311`).

**Result method test.** Exercise [all four methods](errors.md#result-methods)
on both cases. Count one call on the selected branch and zero on the
other. Verify `map` preserves a nested result and `andThen` returns
the next result directly. Reject a different error type in `andThen`
and accept the chain after explicit `mapError` conversion. Count one
evaluation of the `unwrapOr` argument even on success. Cancel a parked
transform and verify that no error handler consumes cancellation.

**Weak property test.** Keep a child while releasing its
[parent](weak.md#a-child-can-outlive-its-parent). A saved strong read
delays destruction. The next read after destruction returns `nil`.
Reject unsupported weak declarations and a `sending` handoff that
would leave a reachable weak alias behind. Compare an owner-aware
[observer](patterns-behavior.md#observer) with a timer using a link
object. Test cancellation during delivery and cleanup with no events.

**Default method test.** Call [`Scored.label`](traits.md#default-trait-methods)
directly and through a generic helper. Repeat through `any Scored` once
erasure works. Require the default for `Bonus` and the replacement for
`Medal`. Reject a missing requirement, a mismatched replacement and
access to a concrete field from a default. Edit the default in another
module and rebuild. Only the bonus label should change.

**Database test.** Run [`findUser`](sync.md#one-query-across-three-receivers)
with a fake driver returning zero, one and two rows, then a driver
error. Count checkouts. A query through a connection or transaction
must use the existing session. Read an uncommitted edit through the
transaction. Reject `User` without the required decoding conformance.

**Wrapper test.** Define [two ID structs](conformance.md#one-field-structs)
with the same integer field. Reject exchanged arguments and bare
integers. Accept `let newtype = 42` as an ordinary binding. Accept
[a foreign trait on a local struct](conformance.md#a-foreign-trait-and-a-foreign-type).
Reject the same implementation on the imported type or its alias.
Use two wrappers with different encodings and check that conformance
lookup selects the right one. Add a public method to the dependency.
Verify it remains unavailable until [explicitly forwarded](conformance.md#explicit-method-forwarding).
Compare layout, generated calls and retain counts for integer and
class payloads. Check that transformations preserve validation.

**Typealias, core traits, and `Hasher` test.** Verify in `finch-sema`,
`finchc`, and `stdlib/core/traits.finch` on macOS arm64 that
`typealias Name<T> = Target` expands transparently across modules while
preserving the underlying nominal owner (**reject** an inherent `impl`
or orphan trait `impl` targeting a foreign type through a local
`typealias`). Exercise prelude `Display` (`description()`), `Equatable`
(`equals(_:)`), `Hashable` (`hash(into:)` with task-local SipHash-1-3
`Hasher` keeping value `self` immutable), `Comparable` (`compare(to:)`
returning `Ordering`), `Default` (`static func defaultValue()`), and
bounded generic synthesis `struct Pair<T: Equatable>: Equatable`.
**Reject** synthesizing `Equatable` or `Hashable` on a generic struct
whose type parameter lacks the required trait bound, and **reject**
sharing a task-local `Hasher` across tasks.

**Associated type test.** Accept `associatedtype Item` and
`associatedtype Iter: Cursor` in traits. Reject `type Item` with a
suggestion to use `associatedtype`. Accept `let type = 42`. Reject
`associatedtype Item = Int` in an `impl`.
Infer [`Scores.Iter.Item`](iteration.md#one-cursor-per-traversal)
as `Int`. Repeat with optional items. Reject [conflicting signatures](traits.md#infer-the-binding-once)
at both locations in either declaration order. Reject an omitted
default as the only evidence for a binding, even with a typed caller.
Verify that two calls to `queryOne<T>` can still decode different types
on one connection.

**Constraint test.** Check [`drain`](traits.md#what-a-where-clause-buys-us)
with matching and mismatched item types. Remove the equality and require
a diagnostic in the generic body even with only matching callers.
Test `where C.Item == Int` with integer and string cursors.
Accept [merge](merge.md#start-with-two-inputs) with two shareable
`Event` streams in either constraint order. Reject different items or
matching task-local items. Check a [theme](patterns-creation.md#abstract-factory)
with different renderers. Reject different fonts at `page`. Reject
ambiguous names, contradictory equalities, `where T: Scored` and two
declarations differing only in constraints.

**Trailing closure test.** Resolve [retry](calls.md#defaults-and-trailing-closures)
with an explicit attempt budget and with the default. Run the
[three-block import](patterns-behavior.md#template-method) and check
hook order. Reject a missing, repeated or swapped label at its source
span before checking bodies. Check that `?` following the last block
consumes the whole call.

**Control flow brace test.** Run [both predicates](calls.md#braces-in-control-flow)
with and without an active user. Expect two lines and zero lines
respectively. For `if`, `while`, `for` and `match`, parse a plain call
followed by a body, then both parenthesized closure forms. Move the
body brace to the next line and require the same parse. Reject the
ungrouped two-block example and suggest parentheses. Keep ordinary
trailing closures valid in a local initializer.

**Indirect scoped test.** Run [the shared cancellation test](scoped.md#passing-scoped-as-a-function)
through an alias and a separately compiled forwarding helper with and
without inlining. Require exactly one exit action on normal return and
on cancellation after arming. Repeat with the acquisition form. Reject
a parking exit argument, a target set containing `scoped` paired with
an unsafe action and a call that loses the cleanup obligation. Verify
an ordinary function of identical type gets no automatic cleanup.

**Prelude test.** Resolve [all five names](prelude.md) without imports
in two independent modules. Print an integer and a string through the
same declaration. Count argument evaluations and run false checks in
subprocesses in both build modes. Exercise a conflicting declaration
and a qualified user function named `tools.scoped`. Only the standard
library declaration gets automatic cleanup. Verify diagnostics for an
unimported `streams.merge` and a freestanding `spawn`.

**Closure inference test.** Run the [counter factory](closures.md)
through two aliases. Check identical results with optimizations off
and on. Compile [a forwarding helper](closures.md#checking-a-forwarding-helper)
in another module. Change a sequential loop to parallel dispatch
without changing the signature. Recheck the caller and reject a
captured write. Change the helper to retain the callback on one path.
Accept an ordinary counter and a captured task-local connection.
Repeat through an indirect call. Check that the saved callback keeps
the checkout alive. Reject sharing it between parallel workers.
Verify that a parked local callback can resume safely.

**Stored closure test.** Run [`pair(fixed)`](closures.md#sharing-a-stored-closure)
and a capture-free job. Require `(42, 42)` for both. Call the counter
locally twice and expect 1 then 2. Reject `pair(counter)` and point
to the captured slot through `Job.run`. Accept a direct child capture
of an array of safe jobs. Add the counter to a copy on one branch.
Reject sharing the merged copy and still accept the original snapshot.
Accept `identity(42)` and reject `identity(fixed)` and the safe array
under `T: Send`. Repeat through a separately compiled forwarding helper.
Change local execution to parallel execution and require clean and
incremental builds to agree. Reject sharing a result whose environment
is unknown. Verify the same diagnostics with inlining enabled.

**Consuming capture test.** Run [`once`](closures.md#giving-away-a-capture)
through a forwarding helper in another module. Accept one invocation
on either exclusive branch. Change the helper to call twice without
changing its signature. Require clean and incremental builds to reject
the same capture. Repeat through two aliases, a loop, a reentrant
callback and an unknown target. Reject a read through a second binding
after transfer. Accept a fresh allocation per call and the reusable
counter. Cancel a child after handoff but before dispatch. Require
zero invocations and one final release.

**Shared socket test.** Run [`ping`](resources.md#sharing-a-socket)
on two workers. Park the read first and expect 42. Repeat with writes
blocked and a readable peer. Pass the socket through a generic
`T: Send` helper, `spawn` and `parEach`. Reject sharing a class
containing the handle and mutable parser state. Race two one-byte
reads on distinct bytes and check each byte is delivered once. Force
short writes and verify no duplication or interleaving within a call.
Cancel active and queued waits separately and verify the next waiter
progresses. Drop one alias while another reads. Close through an alias
with both directions busy, then repeat close and reuse the descriptor.
Require all waiters to finish, preserve committed bytes, ignore stale
wakes and count one native close. Repeat with final release alone.

**Module state test.** Race two tasks in different scopes on a fresh
[module counter](state.md#a-singleton-for-short-updates). Require 1 and 2 in
either order. Repeat with two explicitly constructed counters and
require 1 from each. Check that aliases share increments. Reject module
`var`, a class, a mutex hidden in a struct and an initializer that
starts a task or can fail. Accept passing a local mutex explicitly.

**Memory model test.** Enumerate all six interleavings of the
[two increments and two reads](parallel.md#what-other-tasks-can-observe)
that preserve each task's order. Require exactly three distinct
results in the model. Run the program repeatedly on two workers on
each target with optimizations off and on. Forbid `(0, 0)` in every
run. Native scheduling need never produce every permitted result.
Reject the extra `ordering:` label at its source location.

**Visibility test.** Force each [handoff](parallel.md#when-one-action-happens-before-another)
across workers where supported. Check initialized captures, a complete
transferred graph, request and reply payloads, direct grants and saved
locals after resumption. Have a child increment a fresh atomic counter
in verified cleanup. Expect 1 after a join and after a cancelled
scope drains an unread child with cleanup already armed. Pause the
child between failure notification and cleanup. Require the parent
to wait for terminal publication before reading the error. Repeat
with baseline and optimized ARC. Review the synchronization behind
each handoff even when stress runs pass.

**Atomic counter test.** Run the [counter table](state.md#what-should-atomic-addition-return)
with fresh counters. Adding 4 to 10 must store 14 exactly once.
Expect `add` to return 14 and `fetchAdd` to return 10. Repeat with
−4 from 14 and expect 10 and 14 respectively. Race two `claimFour()`
calls on a fresh counter. Require offsets 0 and 4 in either order and
a final read of 8. Check the [ID sequence](patterns-creation.md#singleton)
starts at 1.

For each addition method, force a failed compare-and-exchange by
changing 10 to 11 before the first attempt to add 4. Pause the
caller after its successful retry, then increment the counter to 16.
Resume the caller. Require `add` to return 15 and `fetchAdd` to
return 11 in their respective runs. Intercept overflow at both
integer limits for each method and verify no wrapped value was
stored. Reject `.oldValue` on the integer result and an update
closure on the counter.

**Service test.** Serve [two handles](state.md#who-can-call-a-service)
in one scope with distinct caches. Verify that requests reach the
right owner. Start a module service and access it through nested
scopes. Reject duplicate starts. Exercise failure and retry, a
cancelled client and shutdown with a full mailbox. Require unavailable
before readiness and closed after shutdown, even through a saved
handle. Verify that no waiter or owner survives shutdown.

**Typed service calls.** Run [three profile methods](state.md#one-owner-several-methods)
through two copies of one `Profiles` struct. Update through the original
and look up through the copy. Invalidate through the original and check
that the saved snapshot still holds the profile while a fresh lookup
through the copy returns `nil`. Check `Profile?`, `Void` and `Bool` replies.
Verify that the factory and all operations run on the same task.
Reject a factory capturing a task-local cache from the parent.
Check that copying a struct argument gives no implicit writeback.
Park a lookup and ensure an update waits. Race two [insertions](state.md#one-call-one-decision)
for one missing ID and require exactly one success. Verify that a
domain failure stays inside a successful service reply. Reject a
returned cache, a reply closure retaining it, a captured connection
and a captured write, including through a separately compiled helper.

**Service error test.** Run the [database wrapper](state.md#domain-failures)
with a successful query, a failed query and a closed handle. Check
both nested cases and the mapped application errors. Verify that a
failed query leaves the next call usable. Reject implicit flattening.
Race a failed query against a parked sibling. With `?` on the mapped
wrapper, cancel the sibling immediately. With `?` on the raw call,
keep the inner error as data.

**Startup test.** Check [one signature](state.md#one-startup-contract)
with an in-memory factory and a [database factory](state.md#fallible-startup).
Use a named `Result<ProfileCache, Never>` factory, then an inline
closure with `StartupError<Never>` in the expected result. Both should
acknowledge readiness with `.ok(())`. Verify a duplicate start returns
`.err(.service(reason))` even with `Never` as the factory error.
Infer `DbError` from the database factory. Reject bare state and a
non-shareable error. Verify that one `?` propagates both `.service`
and `.initialization` failures.
Delay opening and verify that the mailbox refuses requests. Fail
opening, check owner cleanup and retry on the same handle. Require one
ready owner. Race shutdown with a successful open and count one release
on its owner. Ensure a duplicate start skips its factory.

**Factory inference test.** Check [`startCaches`](state.md#when-does-startup-need-an-annotation)
with `Never` and then `DbError` in the signature. Inspect the inferred
factory types for both calls. Pass the same handle twice and require
the second call to propagate a service error. For the unannotated
`ready` binding, diagnose the missing factory error type. Accept
the typed binding and named factory. Reject an isolated `let answer = .ok(42)`,
conflicting error types and propagation of a stored `StartupError<Never>`
into `StartupError<DbError>`.

**Mailbox test.** Force a [reply](sync.md#one-reply-slot-per-service-call)
before the caller parks. Cancel while waiting for capacity, before
dispatch and after dispatch. Verify no withdrawn operation runs.
Abandon an in-flight update, let the owner finish and read back the
change. Count one release of its late reply and check that a new caller
receives only its own reply. Exercise self-calls with a full mailbox.
Check owned captures after the original caller's frame is gone.

**Lost reply test.** Use a [caller outside the service scope](state.md#did-the-service-run-my-request).
Close while waiting for capacity and while queued. Require `.closed`
and zero invocations. Pause immediately after dispatch, then separately
after a durable write. Let shutdown win both waits and require
`.outcomeUnknown`. In the second run, reconcile by ID and count one
order. Discard a late reply once. Publish a success or a domain error
before shutdown and delay caller resumption. Preserve the published
reply. Repeat with caller cancellation and local expiry winning first.
Require cancellation and `.expired` respectively. Reject an exhaustive
match that omits `.outcomeUnknown` without a fallback.

**Cursor conformance test.** Accept `Scores` as a struct returning
`ScoreCursor`. Reject [the empty struct](iteration.md#which-types-can-implement-cursor)
at its `impl` with a class requirement diagnostic even without a
caller. Change it to a class and expect repeated `nil` results.
Reject sharing that instance between children. In another module,
accept the struct for an unrelated trait also named `Cursor`.
Repeat through imports. For [two aliases and a fresh cursor](iteration.md#aliases-and-independent-positions)
expect 10, 20 and 10 with optimizations on and off.

**Cursor test.** Implement [class cursors](iteration.md) with heap
storage first. Compare optimized and baseline runs for nested loops,
explicit aliases, and an escaping cursor. Require zero cursor heap
allocations and zero per-step cursor ARC operations in optimized
direct range and array sums. Inspect the [native loop](cranelift.md#an-array-cursor-as-a-loop).
Test a [transaction with fallible rows](flows.md#where-callbacks-still-pile-up).
Check a second traversal through an alias returns an error. Return
a snapshot cursor from a helper and keep reading on the same task.
Check commit after the loop releases the last cursor reference and
retirement after a read error.

**Early exit test.** Run [`Remaining`](iteration.md#single-pass-sources-and-resource-cleanup)
with and without optimization. Break after 10. Expect 20 from the
saved cursor, then 30 and repeated `nil`. Reject sharing the cursor
between tasks. Repeat with a direct database cursor held by an adapter.
Require a busy commit while active. A second opening through a source
alias must yield `.err(.alreadyStarted)` without advancing the saved
cursor. Resume with the next row. Check commit succeeds after exhaustion
and separately after final release before exhaustion. Count one query
cleanup in each case. A loop that saves no cursor can commit immediately.
For a buffered reader opened in an outer scope, break the inner loop
and resume in the outer scope. Verify the producer drains on outer exit.

**Derivation test.** Use [compiler synthesis](reflection.md) for
`Encode` and `Debug`. Reuse one generated `Encode` implementation with
[JSON and Tiny](encoding.md). Check nested records and error propagation.
Inspect the expansion and MIR. Test a field rename
without a layout change and a field whose type lacks the required trait.
Keep the first native executable independent of this work.

**Nested optional JSON test.** Run the [three encodings](encoding.md#nested-optionals-in-json).
Round-trip outer absence and the fully present string. Expect
`.err(.ambiguousNull)` for `.some(nil)` and for `.some(.some(nil))`
at depth three. Repeat in a record and an array. Require failure of
the whole encoding without a partial string. Accept a present record
containing an ordinary optional field set to `nil` and emit that
field as `null`. Verify that missing-field defaults still apply.

**Synthesis syntax test.** Compile [`struct Point: Encode, Debug`](reflection.md#requesting-synthesis-without-an-attribute)
and `enum Lookup: Debug`. Check that both `Lookup` cases format and
that encoding a `Lookup` fails. Reject a repeated trait, an unsupported
trait and a library trait named `Debug` in the list. Place a handwritten
`impl Debug for Point` in another file and require a duplicate
diagnostic at both declarations. Remove `Debug` from the list and
verify the handwritten method runs while `Encode` stays synthesized.
Remove the redacting method from `impl Debug for AccessToken` and
require a missing-method diagnostic. Accept an empty implementation
of a trait with only default methods.

**Mixed implementation test.** Run the [token example](reflection.md#redact-the-token-and-encode-the-user).
For `User` with handwritten `Encode` and derived `Debug`, require
`{"user_id":7}`, `User{user_id=7;}` and
`User(userID: 7, token: <redacted>)`. Pass the same user through
a generic helper bounded by `Encode`. Verify that only the ID reaches
the encoder. Reject encoding the token directly. Replace the handwritten
implementation with `struct User: Encode, Debug` and diagnose the
missing conformance at `token`.

**Response type test.** Encode [`user.response()`](reflection.md#when-endpoints-need-different-fields).
Require `{"user_id":7}` and `UserResponse{user_id=7;}`. Add a stored
integer to `User`. Only the derived debug output should change. Add
a stored integer to `UserResponse` and check both derived encodings
change. In the original response, replace the listed trait with the
[literal key implementation](encoding.md#customizing-a-single-type).
Expect JSON to use `user-id` and Tiny to fail without returning partial
output.

**Validation experiment.** Feed [`readPort`](reflection.md#validating-decoded-values)
malformed input, zero and 443. Expect a decoding error with zero
factory calls, a range error with one call and success with one call.
Check that encoding a valid port never enables unchecked decoding.

**Decoding defaults test.** Decode each [input record](reflection.md#what-must-appear-in-the-input)
and inspect its fields or error path. Reverse the key order. Change
the `retries` default from 3 to 5 and rebuild incrementally. Only the
omitted value should change. Remove the default and require a missing
key error. Compare each result with a clean build. Give `label` the
default `.some("guest")`. Verify that omission uses it, explicit `null`
yields `nil` and a supplied string survives. Request `Encode` too and
round-trip `nil` through explicit `null`.

**Strict input test.** Add `retrise` alongside `retries`, supply `"443"`
as the port or repeat `port` as `p\u006frt`. Expect a field error and
zero factory calls in each case. Omit only `retries` with its default
restored and check ports 0 and 443 as above.

**Proposed decoding eligibility test.** Apply the [record table](reflection.md#which-records-can-request-decoding)
across two modules. Accept `SettingsInput` and public `Point`.
Reject `Port`, `Interval` and `Ticket`. Add a private `revision` with
a default to a public record. Keep its public constructor callable
but require a diagnostic at `Decode` and `revision`. Make the record
module-private and accept synthesis. Reject a nested `Port` without
`Decode`. Supply a handwritten decoder calling `Port.parse` and verify
that decoding a nested zero reaches the factory and fails.

**Immutable decoding test.** Add [`Decode` to `RetrySettings`](reflection.md#can-an-immutable-field-have-a-fallback)
with the generated initializer in place. Repeat the construction and
copy calls. Decode `{}` and `{"retries":5}`. Expect 3 and 5 respectively
before and after `copy()`. Reject `{"retries":null}` with a type error.

**Handwritten decoder test.** Run the [profile patch table](decoding.md#one-lookup-for-a-partial-update)
against the same starting name each time. Check that `null` clears
the name, omission preserves it and a number fails. Repeat the
lookup with `Field<String>` and require an error for `null`. Omit an
arm from the two-case match and expect an exhaustiveness diagnostic.
Compare the generated and handwritten reads for `SettingsInput`.

**Format library experiment.** Read a [validated port](decoding.md#validating-a-port)
through [`readValue`](traits.md#static-trait-methods) in JSON and
Tiny. Compare the generic call with `Port.decode(from:)`. Check 443 and
0, including a nested port. Require the full error path and one
factory call for 0. Reject an instance method in place of the static
requirement and a call through `any Decode`. Reject extra and duplicate
keys in a nested patch, trailing input and an early success with an
unread key. Retain a reader alias and verify that a late read fails.
Compare peak memory for wide objects and deep nesting with the same
input size.

**Scoped operation test.** Use [scoped cleanup](scoped.md) in a
library permit helper. Reject a parking exit action and a call passing
`acquire: gate.acquire()`. Cancel before handoff, just after it and
while the recovery call is parked. Check both MIR and native behavior.
Expect zero releases for refusal and one per successful acquisition.
Require another caller to acquire the slot after cancellation. Count
no remote failure for cancellation. Check a nested `scoped` without
acquisition and an early `?`. Drain dependent children, then run exit
actions inside out.

**Exit action test.** Compile the [span helper](scoped.md#checking-exit-actions)
in another module. Replace a local update with a socket flush behind
the same signature. Require a diagnostic tracing the call from `onExit`
to the wait on both clean and incremental builds. The same helper
remains legal in the body. Accept a verified concrete default and
reject a replacement that parks. Reject the open `Finishable` call
through both `T: Finishable` and `any Finishable`, even with only safe
implementations in the build. Accept a closure with all targets proven
safe. Reject one parking target, an unknown foreign call, spawning a
child, a propagated error, unbounded recursion or iteration and an
implicit final release with unverified cleanup. Check identical
diagnostics with optimization enabled and disabled. Cancel the valid
body and count one finish. Measure how many callers require rechecking
after the edit.

**Contended cleanup test.** Pause a worker inside the internal queue
lock while another releases a [mutex](sync.md#task-owned-mutual-exclusion).
Repeat for a semaphore and with cancellation pending. Allow a stall
until the holder resumes. Then require one release, no lost wake and
conserved ownership or capacity. Hold the granted waiter off the CPU
and verify release completes without it. Check that neither critical
section parks or calls user code. Reject an ordinary blocking helper
named `unlock`. Fill the retirement queue and verify reserved capacity
for outstanding obligations. Measure contention and cleanup latency.

**Release cost test.** Clear [a subscription array](scoped.md#when-an-assignment-releases-a-collection)
in ordinary code with zero, one and 100,000 distinct final owners.
Count one hook per owner before the next statement. Measure worker
time and stack use separately. Reject the same assignment with an
unknown array length in `onExit` and in a `Drop` hook, including
through an imported helper. Accept a single verified bounded release.
Require the diagnostic to identify the implicit release and its cause.

**Replacement order test.** Run the [screen example](memory.md#what-cleanup-sees-during-assignment)
with optimizations off and on. Require one hook, version 2 and an
empty token field at hook entry. Check that a weak reference to the
token is already empty. Reverse field layout and repeat. Reject a
direct write to `version`. Self-assignment must preserve identity
without triggering cleanup. Retain the old token through another
binding, install version 3 and release that binding. Expect 3.
Repeat replacement through a local, an optional, an array element
and a dictionary entry. Reject MIR that releases the old token
between field writes. Verify a failing replacement expression
leaves the destination intact.

**Idle observer test.** Give an [observer](patterns-behavior.md#observer)
the only claim on a checkout from a one-entry pool. Keep the publisher
and a snapshot of its registrations alive. Send no events. After
`cancel()` expect immediate reuse. Repeat with final handle release
and scoped `disable()`. Verify immediate suppression and reuse at the
next owner cleanup point, including a parked owner and task exit.
Cancel a pending removal twice and register a replacement. Verify one
release and no effect on the replacement. Cancel inside a callback
and let it finish with its checkout. Repeat with an independent alias
and expect reuse only after final release. Reject unbounded `cancel()`
in `onExit`.

**User-defined cleanup test.** Run the [subscription example](resources.md#user-defined-cleanup)
with and without optimization. Expect `true` then `false` and one hook.
Repeat with a struct copy, a saved closure, early cancellation and
an explicit `cancel()`. Verify weak reads fail before hook entry,
fields survive through return and partial construction skips the hook.
Detach the slot from the publisher and transfer the only handle with
`sending`. Verify the receiving task runs the hook on final release.
Reject transfer while a live publisher retains the mutable slot.
Reject implementations on structs or
outside the class's module, direct and generic calls to the hook, a
bound hook, an escaping receiver and a suspending helper. Reject a
handle that owns a possibly cyclic graph even if the handle itself
cannot be in the cycle. Accept an unrelated method named `drop`.
[Collect a dead ring](cycles.md#an-acyclic-resource-owned-by-a-cycle)
with two references to the same handle. Verify one hook after the
sweep and before publication. Keep one live alias and expect no hook
until its release. Count user calls during the sweep and require zero.

**Fallible acquisition test.** Exercise the [generic helper](scoped.md#fallible-acquisition)
with `nil`, `.busy` and `.err`. On an uncancelled return, verify the
internal body and exit action each see the original value once. For
the refusal examples count zero work calls and zero releases. Make
`gate.enter` and `work` return the same error in separate runs. Expect
zero releases for failed entry and one for failed work. Distinguish
a busy gate from an admitted `nil` or `.err`. Cancel before handoff and
verify neither block runs. Cancel after handoff before body entry and
verify only cleanup runs. Reject passing the whole result to `gate.leave`
and reject `acquireResult:` on the prelude function.

**Grant before resumption.** Use a [one-permit gate](scoped.md#cancelled-after-a-grant-but-before-resuming)
and two queued waiters. Pause A after assignment and before dispatch.
Cancel A and inject a duplicate wake. While A is paused, verify that
B cannot take its grant. Resume A. Expect one grant to A, zero calls
to its body, one release by A and one admission of B. Repeat with
withdrawal first and expect zero grants and releases for A. Check
both the parking and parked states. Repeat with a mutex. For an
uncontended grant, inject cancellation after assignment and verify
the same cleanup before body entry. Measure B's wait when A is delayed.
Reject MIR with a cancellation edge that abandons a committed grant
before arming cleanup.

**Pool test.** Run the [single-connection test](sync.md#a-mailbox-as-an-actor).
Retain a connection by direct return, a copied struct, a bound method
and a transaction. Check a cancelled query with a surviving alias.
Expect zero returns for failed acquisition and one after the last
strong release for each successful checkout. Never reissue a dirty
session. Cancel after pairing and before delivery. Verify the reply
slot transfers one claim to cleanup, no user code runs and the manager
gets one return or retirement. Exercise shutdown with outstanding aliases.
Use a one-connection pool for the [nested query](comparisons.md#the-pool-can-deadlock-without-a-mutex).
Wrap only the second checkout in `tasks.withTimeout`. Fire its timer
while the checkout is waiting. Expect `.err(.expired)`, then query
through the original transaction on the same task. Verify one total
grant and no abandoned waiter. The timeout never touched the driver.

**Mutex test.** Start a [counter](sync.md#the-mutex-owns-its-data)
at 10. Save a `read()` snapshot and increment through two aliases with
`update`. Require 10 and 11 as the previous values in either order,
a final count of 12 and an unchanged snapshot of 10. Invoke each
transform exactly once. Reject assignment to its parameter. Test
cancellation on both sides of installation for `update` and `withLock`.
An `.err` reply from `withLock` must still install its replacement.

Race two callers for [one seat](patterns-concurrency.md#monitor).
Expect `.reserved` and `.soldOut` and zero remaining. At one timestamp
race two [admission requests](patterns-reliability.md#rate-limiter)
for one token. Require `.allowed` and `.rateLimited`. Check that a
denied request preserves the refill accounting.

**Multiple mutexes.** Exercise every [`sync.withLocks` signature](sync.md#locking-several-mutexes)
from 2 through 10. Reject one, eleven, a collection, and a replacement
tuple with the wrong length or types. Check mixed payload types and
reverse the arguments. Preserve positions through acquisition and
installation. Detect duplicate handles through aliases before taking
any lock. Start `moveOne` at 1 and 4. Require `Transfer.moved` then
`Transfer.empty` and final counts 0 and 5. Reject a Boolean reply in
that function and check an exhaustive match on its enum result.
Run `moveOne` in both directions and race it against
`moveAndRecord` with overlapping handles. Verify a single acquisition
order, conserved inventory and exactly one log entry per recorded move.

**Partial acquisition.** For each position in a ten-lock call, cancel
while waiting and during direct handoff. Count one unlock per grant
in reverse order and no closure invocation. Cancel a parked closure
and test both sides of installation. A reader acquiring the same set
must see all old values or all new values. Run a subsequent call to
confirm every mutex is available.

**Suspension test.** Park [mutex bodies](sync.md#suspension-while-holding-a-mutex)
on socket reads, timers, service calls and nested acquisitions through
helpers. Require no suspension warning or trap. While the owner waits,
run unrelated work on the same worker and verify that a contender
cannot enter. Resume without replaying the closure. Repeat with
cancellation. Keep rejecting the same waits in mandatory cleanup.

**Lock diagnostics.** Use a fake clock and [task dump](sync.md#debugging-a-stalled-task)
to distinguish a long hold from a long wait. Check IDs, source sites,
elapsed times and queue depth. Verify a slow socket produces no false
cycle. Exercise recursive acquisition and a two-task lock cycle under
a controlled scheduler. Check both edges and cancel one waiter to
drain the fixture. Race handoff with a dump and reject stale edges.
Compare scheduling outcomes with diagnostics enabled and disabled.

**Synchronization test.** Race cancellation with [mutex and semaphore
handoff](sync.md#scoped-synchronization). Check one unlock for each
acquired mutex, including cancellation after the grant but before
the closure starts. With one permit, queue two waiters,
cancel the first during handoff and verify that the second can enter.
Refuse an immediate attempt while busy. Check that available permits
plus held and in-transit grants always equal capacity.

**Shared state test.** Race two callers for a
[shared enum transition](patterns-values.md#typestate). Both install
`.spent`. Only one receives `.ready` and may start transmission.
Cancel that caller after installation and verify the gate stays spent.

**Loop scope test.** Run [`first`](iteration.md#where-the-loop-scope-comes-from)
on a buffered source inside a service scope. Verify the producer has
drained before the caller receives the item and the service is still
running. Break an inner loop and keep reading the outer one. Accept
`updates.cursor(in: scope)` and reject `updates.cursor()` even inside
`withScope` or a loop. A separately declared zero-argument collection
method works for manual calls but cannot satisfy `Iterable` on its own.

**Traversal test.** Use [one factory](iteration.md#do-streams-need-another-trait)
for an array, a live feed and a transaction query. Check optimized
array sums for unused scope setup. Cancel during factory execution
after one producer starts. Verify it drains exactly once. Reject a
stored scope and a task-local connection captured by a reader task.
Retain a buffered cursor past exit and check for `nil` and no live
children. Check the merge bounds on `A.Iter.Item`. A shared
queue can satisfy `Send` without providing independent positions.
Read a numbered queue through two aliases and verify each item is
taken once across both. Compare two independent subscriptions with
an identical set of events. Expect each subscriber to see every event.

**Shared report test.** Run the [two-screen scenario](pattern-review.md#7-what-happens-when-time-or-capacity-runs-out).
Cancel one screen while both await the same report. Verify one fetch,
one update to the remaining screen and no live registrations after
both close. Repeat with one deadline and a surviving waiter. For an
upstream failure shared by both, count one failure at the breaker.

**Single Flight test.** Cancel one of two waiters for a key and
deliver a shared failure to the survivor. Repeat with
[both waiters gone](patterns-concurrency.md#when-the-last-waiter-leaves).
Hold cleanup and admit a third caller with capacity for two reads.
Require a fresh read before cleanup ends. Deliver the old result
late. Verify it cannot wake the new waiter, remove its entry or
populate a cache.
Repeat at capacity one and require the retiring read to occupy its
slot until exit. Check shutdown drains both generations.

**Cache invalidation test.** Pause two readers sharing one
[profile load](patterns-reliability.md#cache-aside) after reading
“Ryan”. Commit “Bob”, invalidate twice and admit two more readers.
With capacity for two loads expect one fetch per group. Finish in both
orders. The first group gets “Ryan”, the second gets “Bob” and a
subsequent hit returns “Bob” without running its loader. Repeat with
the old group's last waiter withdrawing. Only the old read receives
cancellation. Fail the new load and finish the old one late. Require
a fresh load on retry. Reject a task-local transaction capture.

**Cancellation result test.** Run [the profile lookup](tasks.md#cancelling-one-operation).
Check `.ok(profile)`, `.err(.cancelled)` after local cleanup and
`.err(.operation(reason))` for a returned failure, including a domain
case also called `.cancelled`. Propagate either error with one `?`.
Accept an explicit success with `CancellationError<Never>`. Reject
a bare integer body and a match missing local cancellation. Capture a
task-local transaction and update a local counter. Fire an outer timer
while the lookup is parked. Require the outer `.expired` and no inner
recovery. Cancel the ancestor during cleanup and require propagation.

**Operation cancellation test.** Run [two parked reads](tasks.md#keeping-other-work-running).
Cancel 42 and hold its cleanup open. Require the request to return,
43 to remain active and the continuation of 42 to wait for cleanup.
Verify the task identity across the boundary. Check ancestor cancellation
and reject capturing the enclosing scope. In Single Flight,
pause the last withdrawal after removing the old entry. Start its
replacement and deliver the old cancellation. Only the retired fetch
should stop. Require both generations to drain on service shutdown.

**Grouped cancellation test.** Run [two reads with one handle](tasks.md#cancelling-several-operations-together).
Race cancellation through two copies on different workers. Require
one cleanup and one cancelled result per parked operation. Hold one
drain open and let the other finish. Verify a later call skips its
body, including through a copy made after cancellation. Race a new
registration against cancellation and check for lost wakes. Publish
one success or operation failure before cancellation while its peer
is parked. Preserve the published result and cancel only the peer.
Reject `reset()`. Verify an old copy cannot affect a fresh group and
that no registrations remain after all operations and wakes retire.

**Timeout task test.** Run [`timedLookup`](patterns-reliability.md#a-timeout-stays-on-the-calling-task).
Compare task identity before, inside and after the timeout. Require
no child task for the body. Park the query after entry, expire it,
then expect one cleanup, printed 1 and `.err(.expired)`. Reject
passing the same transaction to an explicit child. Verify an inner
expiry lets the outer body continue. Fire the outer timer first in
a separate run. Require inside-out cleanup and no inner recovery.
Start children within the timed scope and verify they drain while
an unrelated sibling in the enclosing scope continues. Deliver an
old timer wake during the next timeout and verify it has no effect.

**Timeout test.** Check [`tasks.withTimeout`](patterns-reliability.md#timeout)
for `.ok(profile)`, `.err(.operation(reason))` on upstream failure
including upstream timeout, and `.err(.expired)` on local expiry.
Verify one `?` propagates either error. Reject a bare integer body.
Accept `.ok(nextCount())` with `TimeoutError<Never>`. Force each side of the
timer race with a test clock. Set a 250 ms timeout and delay the callback
until 258 ms. Publish at 253 ms and keep the result for both success and
operation failure. Deliver the callback first in a separate run and
require immediate subtree cancellation and `.err(.expired)` even if the
body later succeeds. Publish at 249 ms and drain until 260 ms. Require
the original result. Cancel the parent during drain and require
cancellation to propagate. Stall a native call, verify no early return,
then release it and count one cleanup and no live timers.

**Exclusive choice test.** Start the [two slots](patterns-concurrency.md#select)
full. Take once and verify the unchosen slot still holds its job.
Race two takers and require distinct jobs. For the waiting variant,
race arrival against registration and cancellation against assignment.
Require no lost wakeup, no abandoned waiter, and redelivery of an
unacknowledged job. Cancel before assignment and verify the job
remains queued. Acknowledged jobs must never be requeued.
Keep both queues ready and verify alternating assignments. Close
one queue and drain the other. Close both with one delivery pending.
Abandon it and require redelivery before the final `nil`.
As a control, let two destructive reads finish before notifying
either caller. Observe that a race can consume both items.

**Buffering test.** Use a barrier to pause the consumer of a
[buffered feed](flows.md#buffering-and-slow-consumers). At capacity
two, count a parked read against the limit and prove the third read
waits. Resume and expect 1 through 4 in order. With `latest()`, let
the producer finish first and expect only 4, then exhaustion. Repeat
with a superseded error item. Count releases on replacement and early
exit. Reject zero capacity at construction.

**Combining sources test.** Try [chain, zip and merge](merge.md#chain-zip-and-merge)
on the same unequal inputs. For chain, count opens of the second cursor.
Expect zero on an early break and one after normal exhaustion of the
first input. Check exact pairs and permit every valid merge order.
Zip names with scores and reject merging them. Park the left input.
Check that only merge can deliver a right item, then cancel and drain.
Count the unmatched read when the right input ends first in pull zip.

**Ordering test.** Compare dictionaries by entries and sets by
membership across insertion orders and resizes. Accept repeated
identical enumeration. Verify array index order. Compare `parMap`
with omitted, one and eight as limits. Reject zero and negative
limits. Stall a stream consumer and measure peak pending work.

**Bounded map test.** Start with no runtime flag. Omit `limit:` on a
[batch](flows.md#choosing-a-parallelism-limit) of a million IDs.
Park 1,024 calls. Require no admission of item 1,025 and no task or
waiter per remaining ID. Publish the third result first and admit
just one replacement. Finish the batch and check
one result per ID in publication order. Repeat with an error result
and with cancellation at capacity. Require all workers to drain.

Repeat on a stream with a stalled consumer. Count an outstanding
pull, running calls and queued results against the same 1,024 slots.
Publishing a result alone frees no slot. Taking it allows one more pull.

Run both forms with `--finch-par-map-default=4`. Check four slots
when omitted and one or eight when supplied explicitly. Check a runtime
default above 1,024 too. Reject invalid settings before `main` and
leave application arguments after `--` untouched. Reject nonpositive
call limits before any pull or invocation, even on empty input.
Check that tiny inputs start only the workers needed. Measure concurrent
and nested maps, peak live tasks and stack memory separately from output
storage.

**Collection merge test.** Try zero, one and 1,000 sources. Park
999 during opening or reading. Verify the remaining feed advances.
Wake all sources and verify no starvation or duplicate ready IDs.
Break and count live readers. Compare delivery costs with ten and
1,000 idle readers and check for a scan on each item.

**Merge opening error test.** Run the [refused replica](merge.md#when-a-source-fails-to-open)
with two inputs and with a collection. Use barriers to deliver 1
before the refusal and hold 2 until the caller handles it. With
`match`, require 1, one error and 2. With `?`, preserve 1, propagate
the error and drain the parked peer before returning. Repeat with
opening deferred to the first read. Stall the consumer and check
that the error uses one slot. Let all sources fail and consume each
error once before exhaustion. Reject mismatched item types. Separately
cancel the scope between reader admissions and verify cleanup of all
admitted readers without synthesizing a source error. Refuse an
over-budget input set at an explicit application gate before starting
any readers. Verify no partial traversal in that case.

**Ready-first test.** Hold the preferred merge source idle. Require
three successive items from its peer without releasing the stalled
source. Publish from the idle source before refilling its peer.
Require the newly ready source to win the next turn.
Repeat with an error item. Use barriers to verify progress
without relying on timing.

**Pipeline test.** Run the [two-feed example](flows.md#fan-in-and-a-bounded-pipeline)
through public APIs. Leave one source idle and verify progress on the
other. Pause consumption and fill all eight map slots. Verify no
ninth map pull starts. Take one result while the first decoder is
still parked and verify one new pull can start.
Break while a producer is parked. Check that the loop drains all tasks,
retires waits, and releases buffered items exactly once. Verify
[merge](merge.md) rotates among ready feeds and preserves the remaining
feed after one ends. Test error propagation and local recovery.

**Completion order test.** Admit A through D with a limit of four.
Control publication with barriers. Require B, D, C, A in both the
batch array and streaming loop. In the loop, process B before
releasing A. For concurrent publications accept either order and
verify every ID appears once. Run the [error schedule](flows.md#what-if-a-later-result-fails-first).
Hold 1, fail 2, then finish 3. Observe the error before releasing 1.
Propagate it and verify cancellation and cleanup. Repeat with local
recovery and write 3 while 1 is still parked.

**Exit test.** Reject an alias used after a send, including through a
capture, resource lease, or later erased payload. Exercise cancellation
on both sides of queue commitment. Preserve a locked snapshot after edits.

## 6. Scale the Rust bridge and build a service

Support package visibility, incremental summaries, and selected or whole
Rust surfaces. Add opaque handles, typed errors, and blocking wrappers.
Use a slow test database in the [report service](request.md). Verify
a disconnect releases the request's references, invalid bindings fail
before linking and a changed crate cannot silently widen a selected import.
Add an unsupported generic export. Require the whole-crate build to name
it while the selected interface remains unchanged.

## Measurements

Record machine, target, compiler, worker count, and workload. Measure
clean and incremental builds, resident memory per parked task, throughput,
and median and p99 latency under load. Compare with Go under equal work,
concurrency limits, and failure handling. Evaluate movable stacks,
biased counts, cycle collection, lock-free stealing, reference stenciling,
and a second backend independently. See [decisions to test](decisions.md).

### Associated type checking cost

Generate 1, 10, 100 and 1,000 calls against a single conformance. Then
vary the number of distinct conformances at a fixed call count. Compare
[local inference](compiler.md#keeping-associated-type-inference-local)
with equivalent concrete signatures. Record checking time, peak memory,
binding computations, projection lookups and cache hits. Time generic
specialization and code generation separately.

- On a clean build, compute each binding once. More calls may add
  argument checks but must never trigger fresh binding inference.
- Repeat a warm build with no changes, then edit a private body without
  changing its interface. Require zero new binding computations.
- Change an exported `next` result in a dependency. Recheck a consumer
  of `Scores.Iter.Item` and leave an unrelated module untouched.
- Vary projection depth independently. Accept repeated finite paths
  through a known recursive type. Diagnose unresolved cycles and stop
  growing expansions at the work limit. Verify stable diagnostics
  across runs and preserve the failing path.
