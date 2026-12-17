# Design decisions and open questions

The [comparison chapter](comparisons.md) links each design question
to other languages and the behavior we should test in Finch.

## Decisions to preserve

| Area | Direction |
| --- | --- |
| Surface | One spelling per operation. Keep `let`, `var`, labeled calls, and declaration-side `_`. |
| [Prelude](prelude.md) | Make `print`, `assert`, `precondition`, `scoped` and `withScope` available without imports. Resolve declarations by name and labels. |
| Data | Structs have value semantics. Classes have identity, no inheritance, and no sharing between tasks. Use `T?` and shadowing `guard let` for absence. |
| Methods | Use `impl`, labeled function names, and no type-based overloads. |
| [Trailing closures](calls.md#defaults-and-trailing-closures) | Leave the first block unlabeled. Label every subsequent block in declaration order. |
| [Closures](closures.md) | Ordinary function types. Permit retention, infer non-escape and task use. Share mutable captures within one task and reject unsafe cross-task captures. |
| [Construction](construction.md#exporting-a-plain-record) | Infer public memberwise construction and `copy` together for a public struct with defaults for every private field and no explicit initializer. Declare fields once. Constructor parameters would introduce a second field syntax. A modifier or attribute adds an extra declaration choice. Repeated labels complicate renames. |
| [Validation](construction.md#protecting-a-validated-value) | An explicit initializer suppresses both generated operations. A factory alone leaves them available. Removing the private initializer from `Interval` exposes unchecked construction and updates. |
| [Private fields](construction.md#private-fields-and-explicit-initializers) | Omit private labels from both public signatures. Use defaults on fresh construction and preserve stored values on `copy`. A required private field keeps both generated operations module-private. |
| [Definite initialization](construction.md#setting-a-private-let-once) | Initialize every stored field at declaration or during construction on all successful paths. A private field without a default requires an explicit initializer for direct public construction. Initialize `let` exactly once. A parameter default allows a caller to choose the value without assigning the field twice. |
| [Immutable field defaults](construction.md#defaults-on-immutable-fields) | A defaulted `let` supplies a default argument to the generated struct initializer. Decoding follows construction. Omission on `copy` preserves the receiver's value. A fixed field would force configurable records to use `var`. [Kotlin's example](comparisons.md#decoding-and-construction) keeps the field immutable. Use an explicit initializer for a fixed public version. |
| [Struct updates](construction.md) | Keep `self` immutable. Synthesize labeled `copy` for structs. Callers explicitly assign replacement values. |
| Inference | Derive `Send` and cycle facts. Expose `Send` in bounds and keep acyclicity internal. |
| Everyday code | UTF-8 strings, checked arithmetic with explicit wrapping operators, value collections, and [everyday conventions](everyday.md). |
| [String equality](everyday.md#which-strings-are-equal) | Compare and hash exact UTF-8 bytes. The [two spellings of é](comparisons.md#string-equality-and-character-boundaries) occupy two keys in Rust and one in Swift. Preserve external keys and normalize explicitly with `normalized(.nfc)` when matching names. |
| [String traversal](everyday.md#what-is-one-character) | Use extended grapheme clusters for iteration, `count` and `prefix`. Yield a `String` per cluster. Scalar iteration alone can split an emoji. Counting clusters may scan the whole string. Expose `scalars` and `utf8` views. Reject direct integer indexing and check `slice(utf8:)` at scalar boundaries. |
| [Iteration](iteration.md) | Collections and streams share `Iterable.cursor(in:)` and task-local class cursors with `next() -> Item?`. A separate `Stream` trait would introduce competing factories for `for`. Optimize away unused scopes and local cursors when safe. |
| [Loop scopes](iteration.md#where-the-loop-scope-comes-from) | Only `for` may supply a traversal scope implicitly. Ordinary calls pass required scopes explicitly. This keeps the producer lifetime local to the loop even inside a longer-lived service. |
| Abstraction | Traits, named generic parameters, and exhaustive matches. Use `any` only for actual erasure. |
| [Associated types](traits.md#who-chooses-the-item-type) | Use `associatedtype Item` in the trait. The keyword makes the requirement explicit and keeps angle brackets for generic parameters. Infer one binding per conformance from method signatures. Reject missing or conflicting evidence. Omit parameterized traits and explicit `impl` bindings. |
| [Generic constraints](traits.md#what-a-where-clause-buys-us) | Keep direct bounds inline. Limit `where` to associated type equalities and bounds. This covers matching stream items and nested font types without overload search. |
| [Wrappers](conformance.md#one-field-structs) | Use ordinary one-field structs and explicit forwarding. A local struct can implement a foreign trait. No `newtype` keyword. |
| [Default trait methods](traits.md#default-trait-methods) | A body in the trait supplies a default. A matching method in `impl Trait for Type` replaces it. Use the same choice for direct, generic and supported erased calls. |
| [Synthesis](reflection.md#requesting-synthesis-without-an-attribute) | List supported traits on a struct or enum, as in `struct Point: Encode, Debug`. Libraries supply [encoders](encoding.md). No public reflection API. Treating empty blocks as synthesis requests could expose a token after a redaction method is deleted. Bodyless implementations look incomplete and a placeholder adds another meaning to `_`. Switching to a custom implementation requires removing the trait from the list. |
| [Custom encoding and debugging](reflection.md#what-a-type-author-controls) | Choose synthesis, a handwritten `impl` or no conformance independently for `Encode` and `Debug`. Synthesis visits every stored field, including private ones. A handwritten encoder can omit a token while derived debug output respects the token's redaction. Field attributes add compiler rules and key lists repeat names. A single rename may require a manual mapping. |
| [Decoding](reflection.md#what-must-appear-in-the-input) | Only a declared default permits omission. An explicit `null` requires an optional and produces `nil`. Reject unknown keys, duplicates and type mismatches. Requiring every key would break older documents when adding a defaulted field. Changing a default now changes how older documents decode. Test [Swift's missing optional case](comparisons.md#missing-and-null-fields) with a nonempty default. |
| [Handwritten decoding](decoding.md#three-ways-to-expose-presence) | Use `Field<T>` with `.missing` and `.present(T)`. `Field<String?>` can represent a clear operation. A [separate presence check](comparisons.md#detecting-a-missing-key) repeats the key. A third null case would make even non-optional fields handle it. Matching all three outcomes needs nested patterns. |
| [Static trait methods](traits.md#static-trait-methods) | Allow `static func` requirements. `T.decode(from:)` constructs `Self` before any instance exists. Require a concrete type or a named type parameter with the bound. An instance method cannot satisfy the requirement. |
| [Control flow](flows.md#where-callbacks-still-pile-up) | Prefer direct calls, resource handles, and loops to nested callbacks. |
| Failures | Use `Result<T, E>`, explicit `.ok` and `.err`, and postfix `?`. Write `(fetchUser()?).name` after propagation. Reserve `?.` for optional chaining. |
| [Never](values.md#never-has-no-cases) | Use the standard library enum `Never` with zero cases for impossible values. `Result<T, Never>` can only succeed. `Void` permits `.err(())`. |
| [Result inference](errors.md#inferring-the-error-of-a-success) | Infer the error from the factory or context. An unconstrained `.ok` cannot choose `Never`. A fallback would introduce a default error type. |
| [Result methods](errors.md#result-methods) | Provide `map`, `mapError`, `andThen` and `unwrapOr` in the standard library. Keep one error type through `andThen` and evaluate the fallback as an ordinary argument. |
| Visibility | One directory per module, module-private declarations by default, explicit `pub` on types and fields, inferred visibility for generated struct operations, no special filenames. |
| Concurrency | Colorless M:N, `par let`, `withScope`, and supervised children. Actors need no dedicated syntax. |
| [Application state](state.md) | Prefer passing dependencies explicitly. Allow process-wide module `let` bindings for constants, atomics and service handles. No module `var`. Separate handles isolate tests without per-root globals. |
| [Timeout](patterns-reliability.md#timeout) | `tasks.withTimeout` takes a body returning `Result<T, E>` and returns `Result<T, TimeoutError<E>>`. One `?` propagates local expiry or operation failure. Nested results would require two checks. Use `Never` for an infallible body. First publication wins, even if the body beats a delayed timer past the deadline. Draining children can delay return. |
| [Single Flight](patterns-concurrency.md#when-the-last-waiter-leaves) | Cancel on the last withdrawal and allow a fresh fetch as capacity permits. Finishing unused reads wastes capacity. Waiting for cleanup can stall a key indefinitely. Reads may overlap during cleanup, so check identity before publishing a result. |
| [Select](patterns-concurrency.md#select) | Use one owner for waiting and `sync.withLocks` for an immediate choice between protected slots. Racing reads can consume both items. Defer independent reservations and keep general `select` syntax out of Finch. |
| [Atomic counters](state.md#what-should-atomic-addition-return) | `add(_:)` returns the new `Int` for totals and IDs. `fetchAdd(_:)` returns the previous `Int` for batch offsets, matching `Mutex.update`. With only `fetchAdd`, every request counter needed a second addition. [Returning both](comparisons.md#atomic-counter-results) required field selection. Choose one method per update. A later read can see another task's change. |
| [Mutexes](sync.md#the-mutex-owns-its-data) | `read` returns a snapshot. `update` returns the old value so a single-use gate can tell who claimed it. Use `withLock` for a separate reply. Name domain outcomes with enums. This avoids mutable writeback and using captured variables to pass results. Retaining old collections can increase copy costs. |
| [Several mutexes](sync.md#locking-several-mutexes) | `sync.withLocks` accepts 2–10 distinct mutexes using nine fixed generic signatures. Acquire in stable identity order across all argument counts. Preserve caller order for snapshots and replacements. Use a domain enum for decisions. Callers of `moveOne` receive `Transfer.moved` or `.empty`. Defer collections and variadic generics. |
| [Suspension under a lock](sync.md#suspension-while-holding-a-mutex) | Allow suspension without inferred warnings or traps on park. Nested calls can contend normally. Keep locks with the task and expose long holds, contention and wait cycles through runtime diagnostics. Mandatory cleanup cannot park. |
| [Service lifetime](state.md#who-can-call-a-service) | A direct handle selects one mailbox. A scope supervises its owner. Explicit startup and shutdown keep the owner's lifetime independent of retained handles. No inherited registry. |
| [Service startup](state.md#one-startup-contract) | Use one `scope.serve` contract for all factories. Require `Result<State, E>` and return `Result<Void, StartupError<E>>`. One `?` checks readiness and preserves both causes. Avoid separate labels and nested startup results. |
| [Service calls](state.md#one-owner-several-methods) | Use `Service<State>` and `call<R: Send>`. Each closure runs on the owner with shareable captures. Per-call replies let lookup and update differ without paired request and reply enums. Keep message APIs in libraries and omit a separate actor type. |
| [Service errors](state.md#domain-failures) | A delivered database failure differs from a closed service. Preserve nested results in `call`. Map both errors explicitly at the application boundary. Omit `callResult`, implicit flattening and mandatory result wrappers for plain replies. |
| [Communication](flows.md) | Channels stay inside the standard library. Expose scoped operations, iteration, and typed service methods. |
| [Ready results first](flows.md#deliver-ready-results-first) | Independent work must avoid head-of-line blocking. Deliver any ready result or error on demand. Fairness breaks ties among ready inputs. Preserve bounded admission and explicit dependencies such as positional pairing. |
| [Ordering](intro.md#make-ordering-explicit) | Dictionary and set traversal have unspecified order. Preserve intrinsic sequence order. Merge all sources concurrently with one slot per reader and no global ordering. Defer [sorted merge](merge.md#when-would-ordered-merge-help) because an idle source can hold up every result. |
| [Parallel mapping](flows.md#fan-in-and-a-bounded-pipeline) | `parMap` publishes in completion order with an [optional limit](flows.md#choosing-a-parallelism-limit). Waiting for the first input delayed usable results and errors. Carry identifiers for correlation. A streaming slot stays occupied through delivery. |
| [Stream buffering](flows.md#buffering-and-slow-consumers) | Pull by default. Use `buffer(capacity:)` to wait for space and `latest()` to replace a pending snapshot. Dedicated names make loss visible at the call site. Replacing pending items can lose errors too. |
| [Merge inputs](iteration.md#which-sources-can-open-independent-readers) | Document independent reads as a library contract. Skip the `IndependentReaders` marker. A type bound cannot distinguish two aliases from handles to distinct queues. |
| Parallel failure | A failed `par let` with `?` immediately requests sibling cancellation, even before a read. Without `?`, the result stays data. |
| [Ownership](resources.md) | Resources are ARC classes. Copies retain identity. Use scoped operations for prompt cleanup. No move-only types or `Copyable` bound. Preserve data-owning mutexes and exclusive `sending`. |
| [User-defined cleanup](resources.md#user-defined-cleanup) | Use a restricted class `Drop` trait in the defining module. A subscription can outlive its factory and disable delivery on final release. Built-ins alone cannot express this in pure Finch. A cleanup closure can hide a cycle. Apply `onExit` checks and reject unknown or cyclic strong storage graphs. A [cyclic holder](cycles.md#an-acyclic-resource-owned-by-a-cycle) can still delay cleanup indefinitely. |
| [Lazy demotion](counts.md#check-on-demand) | On a proven exclusive in-place update, return an eligible private buffer to local counting. Leave descendants unchanged. The releasing task never demotes. Promote again before sharing. |
| [Pool checkouts](sync.md#checking-out-a-connection) | Use `pool.checkout()?` for a dedicated connection. Ordinary aliases, callbacks and transactions keep it checked out until final strong release. |
| [Committed handoff](scoped.md#cancelled-after-a-grant-but-before-resuming) | Assignment commits a mutex or semaphore grant. Before assignment a waiter can withdraw. Afterwards it arms cleanup, checks cancellation and releases once even if its body never starts. The next waiter may have to wait for it to run. |
| [Scoped cleanup](scoped.md) | Use `scoped { ... } onExit: { ... }` with optional `acquire:`. Run bounded cleanup once on return, error, or cancellation. |
| [Exit action checks](scoped.md#checking-exit-actions) | Infer cleanup safety through calls, imported summaries and implicit releases. Reject unverified paths at compile time. An open trait can gain a blocking implementation, so defer generic cleanup through such traits and any new annotation. |
| [Fallible acquisition](scoped.md#fallible-acquisition) | Keep `scoped(acquire:)` generic. Every returned value arms cleanup, including `nil` and `.err`. Libraries interpret refusal and release only what they acquired. A separate `acquireResult:` would duplicate the policy for one type and require rules for combining errors. |
| [Weak references](weak.md) | Use `weak var` on stored class properties with optional class types. Reads yield ordinary strong optionals. Keep weakness out of signatures and closure captures. |
| Runtime | Early queue stealing for blocked foreign calls. macOS arm64, Linux arm64, Linux x86-64, in that order only. |
| Dependencies | Expect most application dependencies to be pure Finch. Support [whole or selected Rust exports](interop.md) through ordinary Finch imports. |
| [Observation](patterns-behavior.md#observer) | Keep subscription lifetime in the library. Accept the occasional helper for a callback-only API. |

The surface has no `defer` statement. See [resource ownership](resources.md)
and [MIR cleanup](mir.md) for the behavior on each exit path.

The [pattern guide](patterns.md) applies these decisions to 74 cases.
[Following a report request](pattern-review.md) shows how the rules
interact when one of two callers cancels a shared lookup.

## Next language decisions

1. [Concurrent iteration](merge.md#chain-zip-and-merge). Test `chain` for
   sequential inputs and `zip` for pairs. Measure default `parMap` limits.
   Pairing can stall on an idle source. Decide whether subscribers need
   [additional dropping operations](flows.md#dedicated-operations-for-other-loss-policies).
2. [Closure inference](closures.md#compiler-checks). Test separately
   compiled forwarding helpers, indirect calls and open traits. Measure
   when conservative checks reject safe code.
3. [Single-pass sources](iteration.md#single-pass-sources-and-resource-cleanup).
   Test how aliases observe a closed traversal and how a manually
   retained cursor holds the connection. Check that two handles to one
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
