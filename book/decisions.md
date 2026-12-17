# Design decisions and open questions

The [comparison chapter](comparisons.md) links each design question
to other languages and the behavior we should test in Finch.

## Decisions to preserve

| Area | Direction |
| --- | --- |
| [Memory model](parallel.md#what-other-tasks-can-observe) | Safe Finch programs have sequential consistency. Use [Go's approach](comparisons.md#atomic-ordering) so two tasks that each increment then read the opposite counter cannot both see zero. Requiring explicit orderings or offering weaker modes would put that choice on callers. Strong ordering can cost more on some CPUs. Measure the cost while preserving the same public behavior. |
| Surface | One spelling per operation. Keep `let`, `var`, labeled calls, and declaration-side `_`. |
| [Prelude](prelude.md) | Make `print`, `assert`, `precondition`, `scoped` and `withScope` available without imports. Resolve declarations by name and labels. |
| Data | Structs have value semantics. Classes have identity, no inheritance, and no sharing between tasks. Use `T?` and shadowing `guard let` for absence. |
| Methods | Use `impl`, labeled function names, and no type-based overloads. |
| [Trailing closures](calls.md#defaults-and-trailing-closures) | Leave the first block unlabeled. Label every subsequent block in declaration order. |
| [Braces in control flow](calls.md#braces-in-control-flow) | The outermost opening brace starts the body. Both a closure argument inside parentheses and a grouped call with a trailing closure are clear. Looking ahead for a second block can make the first block ambiguous, as [Swift's parser tests](https://github.com/swiftlang/swift/blob/main/test/expr/closure/trailing.swift) illustrate. The extra parentheses let Finch parse before resolving names. |
| [Closures](closures.md) | Ordinary function types. Permit retention, infer non-escape and task use. Share mutable captures within one task and reject unsafe cross-task captures. |
| [Stored closures](closures.md#sharing-a-stored-closure) | Prove individual values safe for direct sharing and infer helper requirements. Reserve `T: Send` for type-wide guarantees. A constant job and a mutable counter have the same type. Rejecting both would lose safe uses, while accepting both would share mutable state. Explicit closure annotations add syntax. Missing proof can still rule out a safe call. |
| [Consuming captures](closures.md#giving-away-a-capture) | Infer at most one invocation across aliases and helpers when a callback consumes a capture. Restricting this to direct child bodies breaks forwarding. A separate [Rust-style call trait](https://doc.rust-lang.org/reference/types/closure.html#call-traits-and-coercions) adds a public distinction. Unknown uses can reject safe callbacks and a change in invocation count can break clients. |
| [Sockets](resources.md#sharing-a-socket) | Share a synchronized, ARC-managed handle like [Go's concurrent connections](https://pkg.go.dev/net#Conn). Exclusive transfer prevents separate reader and writer tasks. A single lock across parked I/O can deadlock a ping. Serialize each direction independently. Callers still coordinate framing and close. Ordinary classes remain task-local. |
| [Construction](construction.md#exporting-a-plain-record) | Infer public memberwise construction and `copy` together for a public struct with defaults for every private field and no explicit initializer. Declare fields once. Constructor parameters would introduce a second field syntax. A modifier or attribute adds an extra declaration choice. Repeated labels complicate renames. |
| [Validation](construction.md#protecting-a-validated-value) | An explicit initializer suppresses both generated operations. A factory alone leaves them available. Removing the private initializer from `Interval` exposes unchecked construction and updates. |
| [Inherent implementations](traits.md#a-small-coherence-rule) | Reserve `impl Type` for the defining module. A sibling initializer could bypass `Interval.create` through public fields. Allowing only extra methods would still require collision rules. Clients can use free functions or eligible trait implementations. The package ownership rule for conformances remains separate. |
| [Private fields](construction.md#private-fields-and-explicit-initializers) | Omit private labels from both public signatures. Use defaults on fresh construction and preserve stored values on `copy`. A required private field keeps both generated operations module-private. |
| [Definite initialization](construction.md#setting-a-private-let-once) | Initialize every stored field at declaration or during construction on all successful paths. A private field without a default requires an explicit initializer for direct public construction. Initialize `let` exactly once. A parameter default allows a caller to choose the value without assigning the field twice. |
| [Immutable field defaults](construction.md#defaults-on-immutable-fields) | A defaulted `let` supplies a default argument to the generated struct initializer. Decoding follows construction. Omission on `copy` preserves the receiver's value. A fixed field would force configurable records to use `var`. [Kotlin's example](comparisons.md#decoding-and-construction) keeps the field immutable. Use an explicit initializer for a fixed public version. |
| [Struct updates](construction.md) | Keep `self` immutable. Synthesize labeled `copy` for structs. Callers explicitly assign replacement values. |
| [Dictionary writes](everyday.md#dictionary-writes-and-removal) | Assignment stores a `V`. With [Swift's deletion shorthand](https://github.com/swiftlang/swift-book/blob/main/TSPL.docc/LanguageGuide/CollectionTypes.md#accessing-and-modifying-a-dictionary), assigning bare `nil` would lose a key. Requiring a setter for every write adds little. Explicit `removing(_:)` costs a reassignment and preserves the distinction between absence and a stored `nil`. |
| [Replacement order](memory.md#what-cleanup-sees-during-assignment) | Install the complete new value before releasing displaced claims, as in [Objective-C ARC](https://clang.llvm.org/docs/AutomaticReferenceCounting.html#arc-runtime-objc-storestrong). Releasing first could expose a dying object to its hook through the owner. Clearing first would expose a temporary empty state and fails for required fields. Both values can briefly coexist. Other aliases can delay cleanup. |
| Inference | Derive `Send` and cycle facts. Expose `Send` in bounds and keep acyclicity internal. |
| Everyday code | UTF-8 strings, checked arithmetic with explicit wrapping operators, value collections, and [everyday conventions](everyday.md). |
| [Integer overflow](everyday.md#integer-arithmetic) | Keep trapping operators and explicit wrapping. Use checked methods returning an optional for the single failure case and saturating methods for clamping. A separate error enum adds little here. Bound the scoring examples because even recoverable or saturating steps can depend on completion order. Preserve ready-first delivery. Exact summation remains a separate library question. |
| [String equality](everyday.md#which-strings-are-equal) | Compare and hash exact UTF-8 bytes. The [two spellings of é](comparisons.md#string-equality-and-character-boundaries) occupy two keys in Rust and one in Swift. Preserve external keys and normalize explicitly with `normalized(.nfc)` when matching names. |
| [String traversal](everyday.md#what-is-one-character) | Use extended grapheme clusters for iteration, `count` and `prefix`. Yield a `String` per cluster. Scalar iteration alone can split an emoji. Counting clusters may scan the whole string. Expose `scalars` and `utf8` views. Reject direct integer indexing and check `slice(utf8:)` at scalar boundaries. |
| [Iteration](iteration.md) | Collections and streams share `Iterable.cursor(in:)` and task-local class cursors with `next() -> Item?`. A separate `Stream` trait would introduce competing factories for `for`. Optimize away unused scopes and local cursors when safe. |
| [Cursor identity](iteration.md#which-types-can-implement-cursor) | Require a class for the standard `Cursor` by declaration identity. A fieldless struct can match `next()` yet lack shared position and qualify for `Send`. A general class constraint would add syntax for other traits. Keep the rule specific to cursors and measure allocations when optimization cannot remove them. |
| [Loop scopes](iteration.md#where-the-loop-scope-comes-from) | Only `for` may supply a traversal scope implicitly. Ordinary calls pass required scopes explicitly. This keeps the producer lifetime local to the loop even inside a longer-lived service. |
| [Cursor lifetime](iteration.md#single-pass-sources-and-resource-cleanup) | Loop exit releases one ARC claim. Automatically finishing the cursor would invalidate a saved reader after `break`. Keep its position and allow it to resume. An active database cursor can delay commit. Retaining a cursor never prolongs its producer's scope. |
| Abstraction | Traits, named generic parameters, and exhaustive matches. Use `any` only for actual erasure. |
| [Associated types](traits.md#who-chooses-the-item-type) | Use `associatedtype Item` in the trait. The keyword makes the requirement explicit and keeps angle brackets for generic parameters. Infer one binding per conformance from method signatures. Reject missing or conflicting evidence. Omit parameterized traits and explicit `impl` bindings. |
| [Generic constraints](traits.md#what-a-where-clause-buys-us) | Keep direct bounds inline. Limit `where` to associated type equalities and bounds. This covers matching stream items and nested font types without overload search. |
| [Wrappers](conformance.md#one-field-structs) | Use ordinary one-field structs and explicit forwarding. A local struct can implement a foreign trait. No `newtype` keyword. |
| [Default trait methods](traits.md#default-trait-methods) | A body in the trait supplies a default. A matching method in `impl Trait for Type` replaces it. Use the same choice for direct, generic and supported erased calls. |
| [Nested optionals in JSON](encoding.md#nested-optionals-in-json) | Reject a present optional whose payload encodes as bare null. Collapsing both cases loses presence on decoding. Automatic tags would change the JSON schema. Use a tagged wrapper explicitly when every state must round-trip. The error depends on the value and can occur at runtime. |
| [Synthesis](reflection.md#requesting-synthesis-without-an-attribute) | List supported traits on a struct or enum, as in `struct Point: Encode, Debug`. Libraries supply [encoders](encoding.md). No public reflection API. Treating empty blocks as synthesis requests could expose a token after a redaction method is deleted. Bodyless implementations look incomplete and a placeholder adds another meaning to `_`. Switching to a custom implementation requires removing the trait from the list. |
| [Custom encoding and debugging](reflection.md#what-a-type-author-controls) | Choose synthesis, a handwritten `impl` or no conformance independently for `Encode` and `Debug`. Synthesis visits every stored field, including private ones. A handwritten encoder can omit a token while derived debug output respects the token's redaction. Field attributes add compiler rules and key lists repeat names. A single rename may require a manual mapping. |
| [Decoding](reflection.md#what-must-appear-in-the-input) | Only a declared default permits omission. An explicit `null` requires an optional and produces `nil`. Reject unknown keys, duplicates and type mismatches. Requiring every key would break older documents when adding a defaulted field. Changing a default now changes how older documents decode. Test [Swift's missing optional case](comparisons.md#missing-and-null-fields) with a nonempty default. |
| [Handwritten decoding](decoding.md#three-ways-to-expose-presence) | Use `Field<T>` with `.missing` and `.present(T)`. `Field<String?>` can represent a clear operation. A [separate presence check](comparisons.md#detecting-a-missing-key) repeats the key. A third null case would make even non-optional fields handle it. Matching all three outcomes needs nested patterns. |
| [Static trait methods](traits.md#static-trait-methods) | Allow `static func` requirements. `T.decode(from:)` constructs `Self` before any instance exists. Require a concrete type or a named type parameter with the bound. An instance method cannot satisfy the requirement. |
| [Control flow](flows.md#where-callbacks-still-pile-up) | Prefer direct calls, resource handles, and loops to nested callbacks. |
| Failures | Use `Result<T, E>`, explicit `.ok` and `.err`, and postfix `?`. Write `(fetchUser()?).name` after propagation. Reserve `?.` for optional chaining. |
| [Optional chaining](values.md#optional-chaining) | Follow [Swift](https://github.com/swiftlang/swift-book/blob/main/TSPL.docc/LanguageGuide/OptionalChaining.md#linking-multiple-levels-of-chaining) and keep an optional member’s existing type. Adding a layer per access preserves the reason for absence but makes a single fallback harder to write. Use explicit binding when the reason matters. |
| [Never](values.md#never-has-no-cases) | Use the standard library enum `Never` with zero cases for impossible values. `Result<T, Never>` can only succeed. `Void` permits `.err(())`. |
| [Result inference](errors.md#inferring-the-error-of-a-success) | Infer the error from the factory or context. An unconstrained `.ok` cannot choose `Never`. A fallback would introduce a default error type. |
| [Result methods](errors.md#result-methods) | Provide `map`, `mapError`, `andThen` and `unwrapOr` in the standard library. Keep one error type through `andThen` and evaluate the fallback as an ordinary argument. |
| Visibility | One directory per module, module-private declarations by default, explicit `pub` on types and fields, inferred visibility for generated struct operations, no special filenames. |
| Concurrency | Colorless M:N, `par let`, `withScope`, and supervised children. Actors need no dedicated syntax. |
| [Operation cancellation](tasks.md#cancelling-one-operation) | Run `tasks.withCancellation` on the current task. A shareable handle lets application libraries request cancellation without controlling an entire task. As with [other cooperative runtimes](comparisons.md#cancelling-an-operation), the request can return before cleanup. |
| [Grouped cancellation](tasks.md#cancelling-several-operations-together) | One handle can stop several operations. Cancellation is permanent and idempotent. Later calls skip their bodies. Resetting would let an old alias cancel replacement work. Use a fresh handle for a new group. Each operation publishes and drains independently. |
| [Named outcomes](errors.md) | Prefer an enum when cases lead to different actions. Return `Result<T, CancellationError<E>>` so callers can distinguish `.cancelled` from `.operation(E)` in one match. An optional adds a layer around the result. A combined timeout enum would expose an impossible expiry case here. Ancestor cancellation stays on its own control path. |
| [Application state](state.md) | Prefer passing dependencies explicitly. Allow process-wide module `let` bindings for constants, atomics and service handles. No module `var`. Separate handles isolate tests without per-root globals. |
| [Timeout](patterns-reliability.md#timeout) | `tasks.withTimeout` takes a body returning `Result<T, E>` and returns `Result<T, TimeoutError<E>>`. One `?` propagates local expiry or operation failure. Nested results would require two checks. Use `Never` for an infallible body. First publication wins, even if the body beats a delayed timer past the deadline. Draining children can delay return. |
| [Timeout execution](patterns-reliability.md#a-timeout-stays-on-the-calling-task) | Run the body on the caller's task with a nested cancellation scope. Spawning would exclude an existing transaction. Choosing by capture could change task identity after a refactor. Handle only local expiry here. Blocking foreign calls can delay cleanup and drivers determine whether a cancelled transaction remains usable. |
| [Single Flight](patterns-concurrency.md#when-the-last-waiter-leaves) | Cancel on the last withdrawal and allow a fresh fetch as capacity permits. Finishing unused reads wastes capacity. Waiting for cleanup can stall a key indefinitely. Reads may overlap during cleanup, so check identity before publishing a result. |
| [Cache Aside](patterns-reliability.md#cache-aside) | Share reads per key and generation. Like [Go's Forget](https://pkg.go.dev/golang.org/x/sync/singleflight#Group.Forget), invalidation separates future callers. Also guard cache insertion by fetch identity. Expiry alone permits stale refills. Serializing I/O delays new readers. Existing waiters may see old data and [external changes](https://learn.microsoft.com/en-us/azure/architecture/patterns/cache-aside) still need coordination. |
| [Select](patterns-concurrency.md#select) | Use one owner for waiting and `sync.withLocks` for an immediate choice between protected slots. Racing reads can consume both items. Defer independent reservations and keep general `select` syntax out of Finch. |
| [Atomic counters](state.md#what-should-atomic-addition-return) | `add(_:)` returns the new `Int` for totals and IDs. `fetchAdd(_:)` returns the previous `Int` for batch offsets, matching `Mutex.update`. With only `fetchAdd`, every request counter needed a second addition. [Returning both](comparisons.md#atomic-counter-results) required field selection. Choose one method per update. A later read can see another task's change. |
| [Mutexes](sync.md#the-mutex-owns-its-data) | `read` returns a snapshot. `update` returns the old value so a single-use gate can tell who claimed it. Use `withLock` for a separate reply. Name domain outcomes with enums. This avoids mutable writeback and using captured variables to pass results. Retaining old collections can increase copy costs. |
| [Several mutexes](sync.md#locking-several-mutexes) | `sync.withLocks` accepts 2–10 distinct mutexes using nine fixed generic signatures. Acquire in stable identity order across all argument counts. Preserve caller order for snapshots and replacements. Use a domain enum for decisions. Callers of `moveOne` receive `Transfer.moved` or `.empty`. Defer collections and variadic generics. |
| [Suspension under a lock](sync.md#suspension-while-holding-a-mutex) | Allow suspension without inferred warnings or traps on park. Nested calls can contend normally. Keep locks with the task and expose long holds, contention and wait cycles through runtime diagnostics. Mandatory cleanup cannot park. |
| [Service lifetime](state.md#who-can-call-a-service) | A direct handle selects one mailbox. A scope supervises its owner. Explicit startup and shutdown keep the owner's lifetime independent of retained handles. No inherited registry. |
| [Service startup](state.md#one-startup-contract) | Use one `scope.serve` contract for all factories. Require `Result<State, E>` and return `Result<Void, StartupError<E>>`. One `?` checks readiness and preserves both causes. Avoid separate labels and nested startup results. |
| [Service calls](state.md#one-owner-several-methods) | Use `Service<State>` and `call<R: Send>`. Each closure runs on the owner with shareable captures. Per-call replies let lookup and update differ without paired request and reply enums. Keep message APIs in libraries and omit a separate actor type. |
| [Service errors](state.md#domain-failures) | A delivered database failure differs from a closed service. Preserve nested results in `call`. Map both errors explicitly at the application boundary. Omit `callResult`, implicit flattening and mandatory result wrappers for plain replies. |
| [Service shutdown](state.md#did-the-service-run-my-request) | Reserve `.closed` for unstarted calls. Report `.outcomeUnknown` if shutdown wins after dispatch. A single error hides the difference between a rejected request and a committed write. Waiting for every reply can stall shutdown indefinitely. Dispatch alone cannot prove that an effect occurred. |
| [Communication](flows.md) | Channels stay inside the standard library. Expose scoped operations, iteration, and typed service methods. |
| [Ready results first](flows.md#deliver-ready-results-first) | Independent work must avoid head-of-line blocking. Deliver any ready result or error on demand. Fairness breaks ties among ready inputs. Preserve bounded admission and explicit dependencies such as positional pairing. |
| [Ordering](intro.md#make-ordering-explicit) | Dictionary and set traversal have unspecified order. Preserve intrinsic sequence order. Merge all sources concurrently with one slot per reader and no global ordering. Defer [sorted merge](merge.md#when-would-ordered-merge-help) because an idle source can hold up every result. |
| [Parallel mapping](flows.md#fan-in-and-a-bounded-pipeline) | Publish in completion order. Waiting for the first input delays usable results and errors. Carry identifiers for correlation. A batch frees a slot on append and a stream on delivery. |
| [Map capacity](flows.md#choosing-a-parallelism-limit) | Use 1,024 slots per batch or stream traversal to overlap parked I/O. An explicit `limit:` overrides the runtime default in either direction. One child per input risks exhausting memory, while a CPU count alone can underuse I/O. Try [Go's worker pool approach](comparisons.md#bounding-parallel-work) with lazy startup. Compare admission before each spawn. The number is an initial choice to measure. Concurrent budgets add up and batch output still grows with input size. |
| [Stream buffering](flows.md#buffering-and-slow-consumers) | Pull by default. Use `buffer(capacity:)` to wait for space and `latest()` to replace a pending snapshot. Dedicated names make loss visible at the call site. Replacing pending items can lose errors too. |
| [Merge inputs](iteration.md#which-sources-can-open-independent-readers) | Document independent reads as a library contract. Skip the `IndependentReaders` marker. A type bound cannot distinguish two aliases from handles to distinct queues. |
| [Merge opening failures](merge.md#when-a-source-fails-to-open) | A failed source yields one error item and ends. Waiting for all opens stalls healthy feeds. Cancelling peers automatically prevents local recovery. Keep `merge` generic and let callers choose `match` or `?`. Earlier deliveries stand. Closing the scope during startup still requires cleanup. |
| [Task capacity](tasks.md#task-limits-and-runtime-exhaustion) | Explicit limits can wait or report typed refusal. Always waiting can deadlock dependent tasks. Making every spawn fallible would force generic merge to expose a separate failure channel. Unrecoverable task allocation failure is fatal with no cleanup guarantee. A local budget cannot guarantee process-wide capacity. |
| [Parallel failure](parallel.md#what-if-the-parent-is-waiting-elsewhere) | A failed `par let` with `?` cancels siblings immediately and interrupts the parent at its next cooperative check, even in a helper. Waiting for a join can hang on an idle socket. Forbidding unrelated waits would restrict ordinary calls. [Python and Kotlin](comparisons.md#when-a-child-fails) show how to interrupt the active body. Keep the original typed error through cleanup. Blocking foreign calls may still delay return. Without `?`, the result stays data. |
| [Ownership](resources.md) | Task-local resources use ARC classes. Trusted shared handles such as sockets retain one synchronized resource. Copies preserve identity. Use scoped operations for prompt cleanup. No move-only types or `Copyable` bound. Preserve data-owning mutexes and exclusive `sending`. |
| [User-defined cleanup](resources.md#user-defined-cleanup) | Use a restricted class `Drop` trait in the defining module. A subscription can outlive its factory and disable delivery on final release. Built-ins alone cannot express this in pure Finch. A cleanup closure can hide a cycle. Apply `onExit` checks and reject unknown or cyclic strong storage graphs. A [cyclic holder](cycles.md#an-acyclic-resource-owned-by-a-cycle) can still delay cleanup indefinitely. |
| [Lazy demotion](counts.md#check-on-demand) | On a proven exclusive in-place update, return an eligible private buffer to local counting. Leave descendants unchanged. The releasing task never demotes. Promote again before sharing. |
| [Pool checkouts](sync.md#checking-out-a-connection) | Use `pool.checkout()?` for a dedicated connection. Ordinary aliases, callbacks and transactions keep it checked out until final strong release. |
| [Committed handoff](scoped.md#cancelled-after-a-grant-but-before-resuming) | Assignment commits a mutex or semaphore grant. Before assignment a waiter can withdraw. Afterwards it arms cleanup, checks cancellation and releases once even if its body never starts. The next waiter may have to wait for it to run. |
| [Scoped cleanup](scoped.md) | Use `scoped { ... } onExit: { ... }` with optional `acquire:`. Run bounded cleanup once on return, error, or cancellation. |
| [Cleanup and contention](scoped.md#what-the-runtime-can-do-during-cleanup) | Keep application exit actions and `Drop` hooks bounded, including implicit releases. Allow audited runtime queue synchronization. Requiring release to finish independently of every worker rules out the queue lock design. Allowing arbitrary synchronous user code could stall cancellation forever. A preempted lock holder can still delay cleanup. Measure that delay separately from ordinary ARC destruction. |
| [Exit action checks](scoped.md#checking-exit-actions) | Infer cleanup safety through calls, imported summaries and implicit releases. Reject unverified paths at compile time. An open trait can gain a blocking implementation, so defer generic cleanup through such traits and any new annotation. |
| [Fallible acquisition](scoped.md#fallible-acquisition) | Keep `scoped(acquire:)` generic. Every returned value arms cleanup, including `nil` and `.err`. Libraries interpret refusal and release only what they acquired. A separate `acquireResult:` would duplicate the policy for one type and require rules for combining errors. |
| [Weak references](weak.md) | Use `weak var` on stored class properties with optional class types. Reads yield ordinary strong optionals. Keep weakness out of signatures and closure captures. |
| Runtime | Early queue stealing for blocked foreign calls. macOS arm64, Linux arm64, Linux x86-64, in that order only. |
| Dependencies | Expect most application dependencies to be pure Finch. Support [whole or selected Rust exports](interop.md) through ordinary Finch imports. |
| [Observation](patterns-behavior.md#observer) | Explicit `cancel()` removes the handler immediately, as [RxJS removes a subscriber](https://github.com/ReactiveX/rxjs/blob/7.8.2/src/internal/Subject.ts#L114-L124). As with [Go's AfterFunc stop](https://pkg.go.dev/context#AfterFunc), a running call may finish. Event-driven pruning can strand a pool checkout indefinitely. Deferring every removal delays explicit reuse. Only final release and scoped `disable()` defer removal to keep cleanup bounded. This needs [runtime support](resources.md#a-subscription-handle) and progress by the owning task. Weak owner expiry alone gives no removal deadline. |

The surface has no `defer` statement. See [resource ownership](resources.md)
and [MIR cleanup](mir.md) for the behavior on each exit path.

The [pattern guide](patterns.md) applies these decisions to 74 cases.
[Following a report request](pattern-review.md) shows how the rules
interact when one of two callers cancels a shared lookup.

## Indirect scoped calls

Allow [checked function references](scoped.md#passing-scoped-as-a-function)
so a test or helper can use the standard operation and a wrapper
interchangeably. Direct calls alone would exclude this use. Use inferred
callback obligations instead of new function types. Reject paths that
lose the proof, even when a particular execution would be safe.

## Competing failures

Use one [first recorded failure](parallel.md#scope-exit-and-failure)
for the parent and all children. A child can signal before its payload
is safe to publish. Parent priority could overwrite that signal and
aggregation would change the caller's error type. Keep later failures
for diagnostics. Scheduling can affect the winner. Ancestor cancellation
still takes precedence through the drain.

## Capturing parallel results

Use [first read within the scope](parallel.md#capturing-a-pending-result)
and resolve before escape or cross-task handoff. Joining at closure
creation can serialize independent work. Letting a pending capture
escape would extend the child lifetime. [Swift restricts escaping
captures](https://github.com/swiftlang/swift-evolution/blob/main/proposals/0317-async-let.md#async-let-and-closures).
Finch instead captures the resolved value at that boundary. A conservative
callback summary can cause an earlier wait even if a particular call
does not retain its argument.

## Next language decisions

1. [Concurrent iteration](merge.md#chain-zip-and-merge). Test `chain` for
   sequential inputs and `zip` for pairs. Measure the 1,024-item `parMap` default.
   Pairing can stall on an idle source. Decide whether subscribers need
   [additional dropping operations](flows.md#dedicated-operations-for-other-loss-policies).
2. [Closure inference](closures.md#compiler-checks). Test separately
   compiled forwarding helpers, indirect calls and open traits. Measure
   when conservative checks reject safe code.
3. [Single-pass sources](iteration.md#single-pass-sources-and-resource-cleanup).
   Test how a saved cursor resumes after a break and how long it
   retains the connection. Check that two handles to one
   consuming queue divide deliveries while distinct subscriptions can
   each receive the same event.
4. [Decoding and construction](reflection.md#which-records-can-request-decoding).
   Try requiring visible memberwise arguments for every stored field.
   [Swift allowed a port of zero](comparisons.md#decoding-and-construction)
   through a synthesized decoder. The proposed check also excludes
   public structs with harmless private defaults.
   Test [format readers](decoding.md#who-checks-the-rest-of-the-record)
   for error paths, alias lifetime and buffering costs.
5. [Shared state](state.md). Measure [atomic counter](state.md#what-should-atomic-addition-return)
   contention and [lock diagnostic](sync.md#debugging-a-stalled-task)
   overhead and tune thresholds for long holds and contention.
   Measure queued closure allocations and mailbox capacity costs.
6. [Inference cost](plan.md#associated-type-checking-cost). Measure
   repeated lookups and deep projections before setting a work limit.
   Check how far a changed binding invalidates dependent modules.
7. [Everyday defaults](everyday.md). Start with Swift-style spelling
   where it fits. Try constant expressions without adding `const`.
8. [Prelude](prelude.md#printing-and-checks). Review the display
   trait and assertion evaluation. Decide which types and traits need
   to be available without imports.

The [technical plan](plan.md) gives the target order and acceptance tests.
The [historical record](gemini.md) preserves earlier alternatives.

## When does a failed transfer consume its argument?

Start with consumption on entry to the sending call. Write a bounded queue
with retry on rejection. Compare destroying the rejected payload with a
result enum that returns ownership. The deciding test is whether a caller
can retry without either copying a mutable graph or accessing a value
already visible to a receiver. Exercise cancellation before and after
commit. Clarify this before freezing the internal handoff contract.

## Which runtime changes earn their complexity?

| Start with | Experiment | Evidence needed to change course |
| --- | --- | --- |
| Guarded fixed stacks | Reservations or movable stacks | Measure parked memory and deep recursion. Require an ABI argument for every live pointer and a failure-safe overflow path. |
| Atomic counts once concurrent | Local counts and promotion | Show retain costs matter. Model publication, nested sharing, migration, and destruction without mixed unsynchronized access. |
| All-atomic reference implementation | Validate [lazy demotion](counts.md#check-on-demand) against reuse with atomic counts | Prove exclusive access, preserve snapshots and check republication. Measure atomic operations separately from bytes copied. |
| Acyclic fixtures | Explicit disconnection or local cycle collection | Test real cyclic graphs, pause distribution, task exit, and transfer. State which cycles remain uncollectable. |
| Locked queues with stealing | Lock-free stealing | Demonstrate less contention without starving new arrivals. |
| Concrete specialization | Shared reference implementations or witness passing | Compare compile time, code size, and runtime on the same generic library. |
| Cranelift for all builds | Optional LLVM backend | Identify a measured code-quality gap worth maintaining two backends. Run the same semantics suite on both. |

## How to revise a decision

Edit the relevant chapter and its acceptance test together. Record the
example that exposed the problem, the alternatives evaluated, the evidence,
and the remaining limitation here. Keep the historical record stable.
A rule becomes implemented only when a runnable test demonstrates it.
