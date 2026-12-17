# Working on Finch

Finch is a proposed native application language with Go-style lightweight
concurrency and Swift-style value types. The book is the current deliverable.
There is no Finch compiler or runtime yet.

## Start here

1. Read [the introduction](book/intro.md), [contents](book/SUMMARY.md), and
   [implementation plan](book/plan.md). Find the chapter that defines the rule
   you are changing.
2. Check [design decisions and open questions](book/decisions.md). Use the
   current chapters when they differ from the [Gemini record](book/gemini.md)
   or [original transcript](archive/gemini.txt). Preserve both historical
   files. Treat their code, ABI layouts, and performance estimates as hypotheses.
3. For a language change, show a short program, its expected behavior, and a
   **Reject** case with the reason for the diagnostic. Update the chapter and
   its acceptance test in the plan together. When revising a decision, record
   the alternatives, evidence, and remaining limitations in `book/decisions.md`.
4. Keep [README.md](README.md) focused on what Finch is, its goals, and how
   to read the book. Keep detailed rules and experiments in the book.

## Check documentation changes

- Add new chapters to [the summary](book/SUMMARY.md). Check links and read
  the affected pages, including their examples.
- After book edits, run `mdbook build` from the repository root. The site
  starts at `target/book/index.html`. Use `mdbook serve --open` to preview edits.
- Building the book does not run Finch examples. Label proposed behavior,
  future syntax, and unmeasured performance goals clearly. Describe a rule
  as implemented only when a runnable test demonstrates it.

## Writing Finch examples

Use `.finch` for source files and `finch` for fenced code blocks. Prefer one
spelling per operation and avoid adding keywords. Follow
[everyday Finch](book/everyday.md) and Swift conventions where they fit
established Finch rules.

### Calls and modules

- A directory defines a module. Declarations are module-private by default.
  Mark public APIs with `pub`. Write explicit function signatures and infer
  local types. Favor clear diagnostics over implicit conversions.
- [Ordered argument labels](book/calls.md) are part of a name. Use caller
  labels by default and declaration-side `_` to omit one. Reject overloading
  by type. Leave the first trailing closure unlabeled and label later blocks
  in declaration order.
- Keep the [function prelude](book/prelude.md) to `print`, `assert`,
  `precondition`, `scoped`, and `withScope`. Recognize compiler support by
  declaration identity.
- Use ordinary [closure types](book/closures.md). Permit retention and infer
  non-escape and task use without annotations. Preserve shared mutable
  captures within one task. Check parallel captures through forwarding helpers.

### Values, types, and errors

- Prefer `let` and use `var` for reassignment. Structs have value semantics.
  Classes have identity and no inheritance. Check ordinary arithmetic
  and use `&+`, `&-`, and `&*` for wrapping.
- Compare and hash [strings](book/everyday.md#utf-8-only) by exact UTF-8
  bytes. Normalize explicitly with `normalized(.nfc)`. Iterate by extended
  grapheme cluster, yielding one `String` each. Use clusters for `count`
  and `prefix`. Use `scalars` and `utf8` for other units. Reject integer
  indexing on strings. Checked `slice(utf8:)` returns `String?`.
- [Infer public construction and `copy`](book/construction.md#exporting-a-plain-record)
  for a public struct when every private field has a declaration default
  and there is no explicit initializer. Otherwise generated operations
  stay module-private. Declare each field once. Omit private labels from
  public signatures and preserve hidden values on copy. An explicit
  initializer suppresses both generated operations. A factory alone
  leaves synthesis intact.
- [Initialize all fields](book/construction.md#private-fields-and-explicit-initializers)
  at declaration or on every successful constructor path. Initialize
  `let` once. In a [generated struct initializer](book/construction.md#defaults-on-immutable-fields),
  a `let` default supplies the argument when omitted. In an explicit
  initializer the declaration already initialized the field.
- Keep [struct receivers](book/construction.md) immutable. Return replacements
  for callers to assign. Synthesize labeled `copy` alongside memberwise
  construction. Omitted fields retain their values.
- Use [traits](book/traits.md) and named generic parameters. Put default method
  bodies in the trait. A matching method in `impl Trait for Type` replaces the
  default. Use [one-field structs](book/conformance.md) for distinct wrappers
  and forward methods explicitly. Local structs may implement foreign traits.
  Finch has no `newtype` keyword.
- Declare [associated types](book/traits.md#who-chooses-the-item-type)
  with `associatedtype Item` in a trait. Infer bindings from declared
  `impl` method signatures. Keep direct bounds inline. Limit `where` to
  associated type equalities and bounds. Use generic methods for per-call
  choices.
- Use enums with payloads and exhaustive `match`. Unwrap optionals with
  `guard let`, `if let`, or `case let`. In `guard let name else`, the unwrapped
  value shadows the optional.
- Spell [fallible results](book/errors.md) as `Result<T, E>` with both types
  explicit. Construct `.ok` or `.err`, recover with `match`, and propagate with
  postfix `?`. Write `(fetchUser()?).name` after propagation. Reserve `?.` for
  optional chaining. Finch has no `try`, `catch`, `throw`, or `throws`.
- Use [`Never`](book/values.md#never-has-no-cases), the empty standard
  library enum, for impossible errors. A factory returning `Result<T, Never>`
  still supplies `.ok(value)`. The service itself can fail to start.
- Keep [`map`, `mapError`, `andThen` and `unwrapOr`](book/errors.md#result-methods)
  in the standard library. Map service and domain failures explicitly.
  Each `?` handles one result layer.
- Request [synthesis](book/reflection.md#requesting-synthesis-without-an-attribute)
  on a struct or enum, as in `struct Point: Encode, Debug`. Synthesis
  includes all stored fields. For a custom implementation, omit that
  trait from the list and write `impl`. Empty blocks never request
  synthesis. Keep formats in libraries. Start without public reflection.
- For [decoding](book/reflection.md#what-must-appear-in-the-input),
  permit omission only with a declared field default. Explicit `null`
  requires an optional and yields `nil`. Reject unknown keys, duplicate
  keys and invalid values. Preserve factory validation. A [handwritten
  decoder](book/decoding.md) reads `Field<T>` with `.missing` and
  `.present(T)`. Use [static trait methods](book/traits.md#static-trait-methods)
  to construct `Self` through a named generic parameter.

### Tasks and isolation

- Ordinary calls can suspend on I/O without `async` or `await`. Schedule many
  green threads on a pool of OS threads (M:N). Use [`par let`](book/parallel.md)
  for fixed calls and `withScope` for dynamic children. Keep children scoped.
  Finch has no detached tasks or dedicated actor syntax.
- A failed `par let` initializer with `?` immediately requests sibling
  cancellation and wakes the parent, even if the binding is unread. Without
  `?`, the result stays data. Drain children before leaving the scope.
- Safe code must be memory safe and data-race free. Automatic reference
  counting (ARC) manages lifetime. [Isolation](book/isolation.md) controls
  access. Atomic reference counts alone cannot make mutable sharing safe.
- Keep all-atomic counts as the concurrent baseline. In the optimized
  runtime, [demote eligible buffers lazily](book/counts.md#check-on-demand)
  on proven exclusive in-place mutation. Leave descendants in their own
  modes and promote again before sharing.
- Derive `Send` for sharing and keep inferred acyclicity internal. Never share
  class instances across tasks. Exclusive `sending` must invalidate every
  sender-side alias. Include a rejection test that reads a second binding
  after transfer.
- Prefer explicit dependencies. Allow process-wide [module state](book/state.md)
  only through `let` constants, atomics and service handles. Pass mutexes
  explicitly.
- On [atomic counters](book/state.md#what-should-atomic-addition-return),
  `add(_:)` returns the new `Int` and `fetchAdd(_:)` returns the previous
  `Int`. Each performs one addition. Use `read()` for a snapshot.
- Use [`Service<State>`](book/state.md#a-service-with-a-private-owner)
  for actors. Start the owner with `scope.serve(handle) { ... }`.
  Every factory returns `Result<State, E>`. Startup returns one
  `Result<Void, StartupError<E>>`. Submit typed closures with
  `handle.call { state in ... }`. Require
  shareable captures and replies. Keep task-local state on its owner.
- [Mutexes](book/sync.md#the-mutex-owns-its-data) own their data. Use
  `read` for a snapshot and `update` to replace it and get the old value.
  For a separate reply use `withLock` with `(replacement, reply)`.
  Prefer named enum cases for domain decisions.
- Use [`sync.withLocks`](book/sync.md#locking-several-mutexes) for 2–10
  distinct mutexes. Keep fixed signatures. Acquire in stable identity
  order and preserve argument order for snapshots and replacements. Use
  a domain enum such as `Transfer` for the decision returned to the caller.
- Allow suspension in mutex bodies without compiler warnings. Keep
  ownership with the task and [diagnose waits](book/sync.md#debugging-a-stalled-task)
  at runtime. Mandatory cleanup must still run without parking.
- [Mutex and semaphore grants](book/scoped.md#cancelled-after-a-grant-but-before-resuming)
  commit at assignment. Preserve the grant through resumption, arm cleanup
  before checking cancellation and release once even if the body is skipped.
- [Stream buffering](book/flows.md#buffering-and-slow-consumers) is
  explicit. Use `buffer(capacity:)` to wait for room and `latest()` to
  replace pending snapshots. Preserve ordinary pull iteration by default.
- [Ordering](book/intro.md#make-ordering-explicit) is explicit. Keep
  dictionary and set iteration unordered. Preserve array index order.
  Use completion order for `parMap` with optional `limit:`. Merge
  all sources concurrently with one pending read or item per source.
- [Avoid head-of-line blocking](book/flows.md#deliver-ready-results-first)
  across independent work. Deliver ready results and errors on demand.
  Rotate only among ready sources. Preserve bounded backpressure.
- Keep channels internal to the standard library.
  Prefer scoped work, bounded pull iteration, typed service calls, and scoped
  or owner-aware event registration. Preserve ordinary control flow across
  I/O, resource acquisition, and iteration.

### Resources and cleanup

- Use [reference-counted classes](book/resources.md) for resources, including
  pool checkouts. Structs and collections copy resource references normally.
  Preserve exclusive transfer without move-only types or a `Copyable` bound.
- Allow the defining module to implement [`Drop`](book/resources.md#user-defined-cleanup)
  for classes proven to reach no strong cycles. Apply `onExit` checks and
  prevent resurrection. Only the runtime calls the hook, once on final
  strong release, after weak invalidation and before field teardown.
  Keep user code out of collector sweeps.
- Separate prompt operations such as unlocking from object lifetime. Write
  [`scoped { ... } onExit: { ... }`](book/scoped.md) with optional `acquire:`.
  Every normal acquisition return arms cleanup with its original value,
  including `nil` and `.err`. Libraries handle refusal explicitly.
  [Check exit actions](book/scoped.md#checking-exit-actions) transitively,
  including implicit releases. Require bounded, infallible work without
  suspension, blocking or spawning. Reject unknown targets at compile time.
- Allow [`weak var`](book/weak.md) only for stored class properties holding
  optional class references. Reads yield strong optionals. Keep `weak` out
  of signatures and closure captures.
- Use [`Iterable.cursor(in:)`](book/iteration.md) for collections and streams.
  Only `for` supplies the traversal scope implicitly. Keep cursors task-local,
  preserve aliases when eliminating allocations and drain producers on exit.

## When implementation begins

- Use Rust for the compiler and runtime. Target only macOS arm64, Linux arm64,
  and Linux x86-64, in that order.
- Build [one executable](book/compiler.md) end to end. Check a typed function,
  lower it to control-flow IR, emit a native object with Cranelift, link the
  Rust runtime, and run it. Verify that `main` computes and prints `42`.
  Keep language rules in the front end and make cleanup explicit before code
  generation. Defer a second backend and ARC optimizations until there are
  working programs to measure.
- Expect most application dependencies to be pure Finch. Support whole or
  selected [Rust exports](book/interop.md) through typed C ABI wrappers.
  Specify ownership, validity, thread safety, blocking, and failure behavior
  at each boundary. Keep Rust layout and unwinding out of the Finch ABI.
- Start with fixed guarded stacks. Test M:N scheduling and stealing queued
  work while a native call is blocked. Before relocating stacks, account for
  saved registers, frame links, compiler-generated pointers, and foreign calls.
  Banning source-level addresses of locals only addresses part of the problem.

### Verify implementation changes

Preserve source locations through checking. Give invalid input a diagnostic
with a location and a useful reason. Add a regression test for each bug and
run generated programs to verify observable behavior. Keep examples and build
instructions in sync with the implemented subset.

- Keep non-test library, compiler, and runtime code panic-free under the
  workspace Clippy lints (`unwrap_used`, `expect_used`, `panic`, `todo`,
  `unimplemented`, `unreachable` = `"deny"`). Isolate only language-specified
  fatal traps (such as checked arithmetic overflow or out-of-bounds traps) in
  dedicated modules with explicit documentation.
- Document the `// SAFETY:` invariant on every `unsafe` block, `unsafe fn`,
  and `unsafe impl`. In `crates/finch-rt/src/**`, pair every non-test `unsafe`
  site with a `// KANI: proof_<name>` traceability tag naming the corresponding
  bounded `#[cfg_attr(kani, kani::proof)]` harness in
  `crates/finch-rt/src/kani_proofs/` (enforced mechanically by
  `crates/finch-rt/tests/unsafe_kani_coverage.rs`). Factor `unsafe` memory,
  pointer, tag, layout, and state-transition logic into small, OS-independent
  `pub(crate) unsafe fn` kernels so Kani and Miri verify the actual production
  `unsafe` functions directly rather than duplicated models.
- Verify any assembly or context-switch changes via the ARMv8-A machine-code
  decoder and symbolic proofs (`sched::asm_verify`), the 20-register hardware
  callee-saved clobber test (`sched::context_aarch64`), and the `nm` +
  `otool -tv` object disassembly gate in `./scripts/verify-unsafe.sh`.
- Whenever adding or modifying anything involving `unsafe` code, pointer
  tagging, memory or ABI layout, ARC/collection/codec internals,
  scheduler/sync state machines, or FFI shims, you **MUST** run
  `./scripts/verify-unsafe.sh` (which executes Miri under both **Stacked
  Borrows** and **Tree Borrows** with
  `-Zmiri-strict-provenance -Zmiri-symbolic-alignment-check -Zmiri-preemption-rate=0.05`
  and leak detection, `--features kani-check` type-checking, Clippy, and smoke
  runs, and real `cargo kani` bounded model-checking proofs when `cargo-kani`
  is installed). Expand Miri tests and `#[cfg_attr(kani, kani::proof)]`
  harnesses whenever new `unsafe` operations or invariants are introduced.
- Test success, failure, cancellation, and cleanup. Never expose mutable
  sharing across tasks while isolation checks are incomplete.

Run these checks from the Cargo workspace root before landing changes:

```sh
cargo fmt --all -- --check
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
./scripts/verify-unsafe.sh
```
