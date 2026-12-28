# Working on Finch

Finch is a native language for applications and services. Aim for Swift-style
clarity, Go-style lightweight concurrency and a useful standard library.
A small program should read like ordinary sequential code even when I/O
suspends. Keep the common path short, the ownership rules predictable and
the cost of parallel work visible. Prefer one spelling per operation.

## Start here

1. Read the [introduction](guide/src/intro.md), [contents](guide/src/SUMMARY.md)
   and the chapter that defines the behavior you are changing. **The Finch
   Programming Language** in `guide/src/` is the authoritative guide.
   Check it against the compiler and tests. Reconcile discrepancies in the
   same change. Keep proposals distinct from implemented behavior.
   Follow [the RFC instructions](docs/rfcs/AGENTS.md) for a proposal. Give a
   new RFC the next number in [docs/rfcs](docs/rfcs/README.md), as in
   `0042-short-name.md`. Its file never moves. The index holds its state.
2. Treat `book/` as a historical design archive. Preserve `book/gemini.md`
   and `archive/gemini.txt` unchanged. Keep [README.md](README.md) focused
   on what Finch is, its goals and how to read the book.
3. Follow the [toolchain map](crates/README.md) or [standard library
   map](stdlib/README.md). Reproduce the problem in a small `.finch` file.
   Add a regression test, including the observable result. For a language
   change, include a working example and a **Reject** case explaining the
   diagnostic and its source location. Update the relevant chapter.
4. Keep changes focused. Remove duplicated logic, explain invariants and
   prefer small modules. Commit completed, tested changes in reviewable
   pieces. Preserve unrelated work in a shared checkout.

## Writing Finch

- A directory defines a module. Mark public declarations `pub`. Use
  explicit function signatures, infer locals and prefer `let`. Use
  `@Test import` for dependencies used only by inline tests. A
  [`*_tests.finch` file](guide/src/testing-formatting-and-editors.md#test-files)
  is for tests as a whole.
- [Ordered argument labels](guide/src/functions-and-closures.md) distinguish
  names. Use labels by default and declaration-side `_` to omit one. Reject
  overloading by argument type. Limit declarations, closures and function
  types to 32 source parameters, including defaults. Exclude the implicit
  receiver and compiler-added arguments. Leave the first trailing closure unlabeled
  and label later blocks in order. Infer closure retention and task use,
  including through forwarding helpers. Preserve shared mutable captures
  within one task. Declare `((A) -> B) & Send` for a stored closure that
  several tasks call and for a trait parameter that implementations may share.
- Keep the [function prelude](guide/src/stdlib/prelude.md) to `print`,
  `assert`, `precondition`, `scoped` and `withScope`. Identify compiler
  support by declaration identity. Prefer a library method over a keyword.
  Put values in text with [f-strings](guide/src/printing-and-formatting.md).
  `"\(value)"` is an error.
- Give every public error `Display` and `Debug`. Derive `Debug` for other
  public data.
- Use checked arithmetic by default, `&+`, `&-` and `&*` for wrapping and
  named bounds such as `Int.max`. Prefer typed units and named constants.
- [Strings](guide/src/strings-and-collections.md) compare and hash by exact
  UTF-8 bytes. Normalize explicitly. Iterate by extended grapheme cluster
  and count clusters for `count` and `prefix`. Use `scalars` or `utf8` for
  other units. Reject integer indexing. Checked `slice(utf8:)` returns `String?`.
- Keep struct receivers immutable. Return replacements with `copy`. Follow
  the [construction and visibility rules](guide/src/structs-and-classes.md)
  for field defaults, memberwise construction and generated `copy`. Preserve
  hidden fields. An explicit `init` suppresses both generated operations.
  Initialize every field on all successful paths and initialize `let` once.
- Use [traits and named generics](guide/src/traits-and-generics.md).
  Keep direct bounds inline and associated-type constraints in `where`.
  Infer associated types from implementations. Put default bodies in the
  trait. A module may own the trait or the implementing type. Use a
  one-field struct for distinct identity and `typealias` for a synonym,
  including one with some generic arguments fixed.
- Give a new trait one ability. Add a second method only if every type that
  has the first can supply it. A default must be right for every type, so
  require a method whose default could only return an error. Declare `: Send`
  if every implementer is. Add no trait without a generic function that takes
  it. Let one trait own each associated type and others inherit it.
- Use [exhaustive matches](guide/src/enums-and-matching.md) and named enum
  cases for decisions. Prefer destructuring to positional tuple reads.
  Unwrap with `guard let`, `if let` or `case let`. Use
  [`Result<T, E>` and `?`](guide/src/error-handling.md) for fallible calls.
  Each `?` handles one layer. Use `(fetchUser()?).name` after propagation
  and `?.` for optional chaining. Keep `map`, `mapError`, `andThen` and
  `unwrapOr` in the library. Use `Never` for impossible errors.
- Request [codec synthesis](guide/src/json-and-rust-interop.md) in the type
  header. Derived codecs include all stored fields. Enum JSON uses `case`
  and, for payloads, `data`. Omission needs a declared default. An optional
  accepts `null`, and `= nil` also permits omission. Reject duplicate,
  invalid and unknown fields by default. `ignoringUnknownKeys: true` is
  opt-in. A handwritten decoder can distinguish `Field.missing` from
  `.present`. Keep wire formats in libraries.

## Design for the whole machine

Every API should let a caller use all the cores without extra work or
surprises. Green threads and checked sharing make that possible. Decide
these points when you design an API, and answer them in its proposal and
review:

- **Allow parallel use.** Make values and handles `Send`. Let several
  tasks call a shared handle at once, or wait for a turn. Return `.busy`
  only where waiting could never end. Keep a type or a callback on one
  task only for a specific reason, and write that reason in its
  documentation. List such a type in [the guide's table](guide/src/isolation-and-sending.md#types-that-stay-on-one-task).
- **Let tasks move.** Tie nothing to an OS thread. Hold no thread-local
  state or thread-owned lock across a wait. Name the foreign API or
  invariant behind every exception.
- **Keep the work parallel.** Do not take parallelism away from a database,
  a file system or the caller to simplify the implementation. If a limit
  seems to require it, look for a design that keeps both.
- **Bound the memory.** Use backpressure, batches and permits. A fast
  producer or a large result must not grow memory with its size.
- **Make the short call the good one.** The default should be safe and
  fast. Do not make callers choose between two calls to get parallel work,
  or tune a size to avoid a stall. Keep order, failure and cancellation the
  same with one worker and with many.
- **Measure it.** Run with one task, with one per core and with many more.
  Compare throughput, peak memory and idle cores.
  Run `python3 -I scripts/test-scaling.py` after a runtime change. Tasks that
  share nothing must not meet at a global counter or lock.

## Sharing, transfers and concurrent work

- [Choose the type](guide/src/choosing-a-type.md) by the behavior the
  caller needs. A `struct` copies its value, including references it holds.
  A `class` shares identity. A shareable class allows overlapping calls.
  An `actor` shares identity and serializes a whole method, including its
  waits. Put a decision and its update in one turn. Keep slow I/O outside
  the turn where possible. A class can own a mutex or a smaller actor.
- ARC manages lifetime. [Isolation](guide/src/isolation-and-sending.md)
  protects access. Infer `Send` through actual fields and payloads. A class
  with fixed, shareable fields can be shared. Ordinary mutable fields stay
  task-local. Atomic reference counts do not synchronize field access.
- Use caller-side `move value` for exclusive transfer. Infer obligations
  through forwarding functions. Keep ordinary signatures free of `sending`
  annotations. Reject reads through every sender-side alias after an
  identity transfer, including after the join. A returned object receives
  a fresh binding. Test both return and rejection through a second binding.
- Use [`par let`](guide/src/green-threads.md) for fixed calls and `withScope`
  for dynamic children. Keep tasks structured. An initializer that fails
  through `?` wakes the parent and requests sibling cancellation even when
  unread. A plain `Result` remains data. Drain children on scope exit.
- Preserve [actor semantics](guide/src/actors-locks-and-cleanup.md). Bound
  the mailbox at 64 waiting requests, admit the oldest live waiter first
  and skip cancellations. A wait cycle of actors, mutexes and joins reports
  the call sites. It traps if nothing can cancel one of its tasks and
  otherwise warns once. Waits for permits, streams, timers and sockets end
  the search. Reclaim unreachable actor groups. Use `Service<State>` for an
  explicit scoped owner and fallible startup. The factory returns
  `Result<State, E>`. Keep call captures and replies shareable.
- [Mutexes and atomics](guide/src/stdlib/sync.md) own noncopyable storage.
  Borrow them or move them into a fixed class or actor field. Share the
  owner. A struct cannot contain the raw storage. `Atomic<Int>.add` returns
  the new value and `fetchAdd` the old one. Permit only immutable constants,
  atomics and service handles at module scope.
- Use `withLock` for a replacement and reply, `sync.withLocks` for 2–10
  distinct mutexes in stable acquisition order and `withPermit` for bounded
  work. Preserve argument order and task ownership across suspension.
  A grant commits at assignment. Arm cleanup before checking cancellation
  and release once even if the body never starts.
- [Iteration](guide/src/stdlib/streams.md) pulls by default. `items.iter()`
  opens a new sequence traversal. `cursor.iter()` aliases its position.
  `break` and early return preserve that cursor. For a stream, `for` or
  `withCursor` owns and drains the traversal. Never let a borrowed cursor
  escape. Preserve aliasing when optimizing allocations.
- Finch has no channel type. Pass values between tasks through a stream
  with an explicit `buffer(capacity:)` or `latest()`, or through the
  `Feeder` of a `streams.worklist`. Preserve array order, unordered
  dictionary and set iteration, completion order for `parMap` and input
  order for `parMapOrdered`. Merge ready sources without head-of-line
  blocking. Bound work and pending reads.

## Standard library and resource lifetimes

- **Make the usual call handle cleanup.** A caller reading a local file
  should be able to open it, read it and return. A file or reader alias
  keeps the descriptor alive. Use [the resource guide](guide/src/stdlib/resource-lifetimes.md)
  when reviewing an API. Document who owns the resource and whether a
  retained reference remains usable.
- If a specific end point matters, provide `resource.use { value in ... }`.
  When the library also acquires the resource, a named operation such as
  `io.withReader` or `sql.withTransaction` can own the whole interval.
  Handle normal return, early `?`, errors and cancellation. Keep
  `scoped { ... } onExit: { ... }` available for custom cleanup and the
  implementation of these helpers. Avoid requiring that boilerplate in
  application code and examples.
- Separate publishing, flushing or committing from releasing storage.
  Finish fallible work on the ordinary path and report failures. Preserve
  a body error. On cancellation abandon partial work and release or hand
  off cleanup without waiting. Test surviving aliases, late failures,
  cancellation during a wait and repeated close.
- Implement [`Drop`](guide/src/structs-and-classes.md#deterministic-final-cleanup-with-drop)
  only in the defining module for classes proven to reach no strong cycle.
  Run it once on final strong release, after weak invalidation and before
  field teardown. Prevent resurrection. Keep user hooks out of collector
  sweeps. `weak var` is for optional class references in stored properties.
- Check exit actions and implicit releases transitively. Require bounded,
  infallible work without suspension, blocking, spawning or unknown calls.
  Every normal `scoped(acquire:)` return arms cleanup with the same value,
  including `nil` and `.err`. Handle acquisition refusal explicitly.
- Put documented public operations first, private helpers below and tests
  in `*_tests.finch`. Aim for files of 500 lines or fewer.
  Give each production file a compiling `finch` example in its opening
  comments. Register files in [standard_sources.rs](crates/finch-sema/src/module_loader/standard_sources.rs).
  Add a guide and a [generated reference page](guide/src/api/index.md)
  for new imports. Document native declarations in `stdlib/native-docs.tsv`.
  Keep the compiler, book, LSP and examples in sync. The `finchc` test
  `public_resource_owners_have_a_managed_path_in_the_guide` reviews
  lifetime operations in the generated public API catalog.

## Implementation and verification

Target **macOS arm64, Linux arm64 and Linux x64**. Use `arm64` and `x64` in
user-facing names. Keep target triples and external tool identifiers intact.

- Keep rules and diagnostics in the front end. Check typed modules in
  `finch-sema`, make control flow and cleanup explicit in `finch-mir`,
  verify MIR, emit native objects with Cranelift in `finch-codegen` and
  link `finch-rt`. Use `finch-interp` for supported MIR comparisons.
  Test the generated executable too. Preserve source locations throughout.
- Prefer Finch for application logic and protocols. Wrap existing Rust
  crates through [typed bindings](guide/src/rust-interop.md). Provide a
  small Finch API when native Rust conventions would burden callers.
  Put foreign calls in [Rust adapters](guide/src/rust-ffi.md). Specify
  ownership, validity, thread use, blocking and failure. Keep Rust layout
  and unwinding out of the ABI. Use the [runtime bridge](guide/src/rust-runtime.md)
  for supported futures and callbacks.
- Schedule green threads over OS workers. Preserve work stealing during a
  blocked native call. Start each task on a guarded 64 KiB stack. Grow
  by linking guarded segments before entering a frame that will not fit.
  Keep live frames at stable addresses across calls and suspension. Pool
  at most two empty ordinary segments per worker. Measure machine frames
  after register allocation and include every unchecked callee in the bound.
  Keep atomic ARC as the concurrent baseline. Leave an exclusively owned
  shared buffer with counted children shared when editing it, and share each
  new child before storing it. Demote other buffers only at proven exclusive
  mutation. Promote before sharing and treat descendants independently.
- Keep non-test code panic-free under workspace Clippy lints. Isolate
  documented language traps. Every `unsafe` block, function and impl needs
  its own `// SAFETY:` invariant. Pair each production unsafe site in
  every crate with `// KANI: proof_<name>` naming a scheduled harness
  in that crate. Keep unsafe operations in small shared kernels. Test the
  production functions directly in Miri and Kani, including code generated
  by `finch-bindgen`. An annotation alone gives no evidence of execution.
  The gate runs every function marked as a Kani proof, within a time
  limit and 8 GB of memory. Run a single proof through
  `python3 -I scripts/kani_memory.py -- cargo kani ...`, which has the same
  memory limit. Name one that Kani cannot finish `smoke_` and leave it unmarked.
  Use the [entry audit](docs/verification-report.md#does-the-proof-enter-the-operation)
  to see which operations the named proofs can actually reach.
- For [function contracts](docs/verification-report.md#which-side-of-a-call-did-we-check),
  distinguish the caller's obligations from the implementation's guarantees.
  Register `proof_for_contract` targets in `DIRECT` and additional functions
  with caller preconditions in `CALLER_CHECKS` in
  [the contract audit](scripts/kani_contracts.py). Exercise real callers
  and demonstrate that a broken handoff fails at the intended boundary.
- For unsafe code, pointer tags, memory or ABI layout, ARC, collection
  or codec internals, scheduler and synchronization changes or FFI shims,
  **run `./scripts/verify-unsafe.sh`**. It checks coverage, `kani-check`,
  smoke tests, assembly and Miri with Stacked and Tree Borrows. Preserve
  strict provenance, symbolic alignment, preemption and leak checks.
  The full script requires Kani. Use `--native-miri` only for the separate
  native and Miri stages. [Review the proof](docs/verification-report.md#how-to-read-a-kani-result)
  against a concrete failure. Exercise the production operation, require
  a witness for important branches and record the minimum cover count in
  [the checker](scripts/kani_results.py). Confirm that a deliberately
  broken version fails the intended assertion in a disposable copy.
  Report any unavailable tool or skipped check explicitly.
- When strengthening a proof, add a production edit and expected assertion
  to [the mutation catalog](scripts/kani_mutations.json). Run
  `python3 -I scripts/kani_mutations.py --case NAME`. Check both the
  [fault and the restored source](docs/verification-report.md#would-these-proofs-catch-a-mistake).
- For assembly or context switches, [verify both architectures](scripts/verify-asm.sh).
  Run the decoder checks and optimized native register and stack tests
  (`sched::context_arm64` or `sched::context_x64`). Keep the macOS
  `nm`/`otool` and Linux x64 object checks. Check target-specific paths
  on the matching platforms in [toolchain CI](.github/workflows/toolchains.yml).

### Build and test from the repository root

The compiler embeds the standard library. Rebuild the tools and matching
runtime before testing changed imports or builtins. A compiler refuses a
runtime from other sources, so build both after an edit in the runtime.
Prefer the checkout's binaries over a stale installation.

```sh
cargo build --release --locked -p finch-pkg -p finchc -p finch-lsp -p finch-rt
export PATH="$PWD/target/release:$PATH"
# Replace io with the affected module. Test both profiles for ownership changes.
target/release/finchc test stdlib/io --release --runtime-lib "$PWD/target/release/libfinch_rt.a"
```

Add chapters to [SUMMARY.md](guide/src/SUMMARY.md). Label every code fence
with its language. Use `finch` for runnable examples and `finch,compile_fail`
for rejections. Hide setup lines with `# ` when useful. Reserve `ignore` for
fragments that cannot run independently. Check links and read the rendered
chapters at desktop and narrow widths. `mdbook serve --open` previews
`target/book/index.html`. For Rust interop changes also run
`python3 -I scripts/test-rust-guide.py`.

```sh
finch doctest guide/src
finch doctest guide/src --run --extended --deny-warnings
mdbook build
mdbook build guide
```

For library changes run `python3 -I scripts/test-stdlib.py` with a rebuilt
release compiler and runtime. Compare against an independent implementation
where the contracts agree. Use [the reference suites](stress/README.md#standard-library-reference-checks)
for examples and keep Finch-specific behavior in the module tests.
For each new module, adapt cases from three maintained projects and
add the sources to the [module test index](stress/stdlib/reference/README.md).
Run `cargo test --locked -p finchc --test stdlib_native_exec` to check
the permalink format and execute the suites.
For archive changes also run `python3 -I scripts/test-archives.py` to
exchange ZIP and tar files with independent readers and writers.
For JSON, TOML, regex or Unicode changes run `python3 -I scripts/test-conformance.py`
against the [offline upstream suites](stress/stdlib/conformance/README.md).
For `Decimal` or `money` changes run `python3 -I scripts/test-decimal.py` to
compare random cases with Python's `decimal`.

For compiler changes run `python3 -I scripts/test-compiler.py` with the
rebuilt release compiler. The [edit suite](stress/README.md#incomplete-editor-input)
preserves failing inputs for replay. Keep a small regression test for
every fix, including an accepted case when adding a diagnostic.

For scheduler, task cancellation, I/O or Rust bridge changes, also run
`python3 -I scripts/profile-runtime.py --no-trace` with the matching
release tools. Use the [runtime traces](stress/README.md#trace-the-runtime)
to check thread creation, stack reuse and polling. Compare each workload
with its idle baseline on the same host. For stack and join changes,
include `--suite bursts` and verify guards and releases with `--stack-check`
under Linux strace or macOS kernel DTrace.

Before landing, run the workspace gates. Record what passed, any failures
and what remains unverified.

```sh
cargo fmt --all -- --check
cargo build --locked -p finch-rt
cargo test --workspace --locked
cargo clippy --workspace --locked --all-targets -- -D warnings
./scripts/verify-unsafe.sh
```

For a release candidate, review the [1.0 checks](docs/release-readiness.md)
and follow [the packaging and tagging guide](docs/releasing.md). A stable
tag push publishes all three tested toolchains with their checksums once
every native and safety job passes. Rehearse locally without pushing a tag.
