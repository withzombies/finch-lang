# Erlang/OTP stack regressions in Finch

The review screened three public issues, 211 commit subjects and 70
entries from the [ERTS release notes](https://www.erlang.org/doc/apps/erts/notes.html).
It also checked [compiler release notes](https://www.erlang.org/doc/apps/compiler/notes.html).
Those counts include merges, backports, new features and unrelated uses
of “stack” such as the network stack. The cases below group related
failures by what a Finch program can observe. The search can miss
reports that use different terminology.

## Recursive receives and returns

- [OTP-14782](https://www.erlang.org/doc/apps/erts/notes.html#erts-10-0)
  could leave a recursive receive waiting for a reply that had arrived.
  [OTP-18383](https://www.erlang.org/doc/apps/erts/notes.html#erts-13-1-4)
  involved [stale stack state during receive bookkeeping](https://github.com/erlang/otp/commit/508b6e55b61f34fd768833510a30e8e72bbc4c6e).
  Finch uses a separate result slot per child. In
  [erlang_replies.finch](erlang_replies.finch), up to 512 nested callers
  issue requests at the same source line. Every child reaches its reply
  before the first read. The task consumes them inside out, checking
  each level and its inherited span. A second run gives the root the
  only pool slot, so nested work can run inline.
- [OTP-14677](https://www.erlang.org/doc/apps/erts/notes.html#erts-9-2)
  and [OTP-14734](https://www.erlang.org/doc/apps/erts/notes.html#erts-11-0)
  lost caller or return information during tracing. OTP also fixed
  [recursion accounting](https://github.com/erlang/otp/commit/ddbe7a72747f46802288f698a98688ba3d8b55e4)
  and [exception handling in traced calls](https://github.com/erlang/otp/commit/7dddd335c6a892592b064f3699d80b1d57f2c629).
  The reply test checks Finch's [application spans](../../guide/src/stdlib/observability.md)
  on success and when an inner reply is an error. Every span must have
  a unique ID, the right parent, completion order and status. Only the
  rejecting frame and its callers report the error. The tracer must have
  no active span after each run.
- OTP's [last-call optimization](https://www.erlang.org/doc/apps/erts/notes.html#erts-10-4)
  can discard frames before a built-in call. [Finch's narrower rule](../../guide/src/green-threads.md#recursive-calls-and-task-count)
  retains the initial child and its join. [Tail-call tests](../../crates/finchc/tests/tail_recursion.rs)
  check the generated loop, simultaneous updates, cancellation and pool
  reuse. A sibling, cleanup or observable call must survive optimization.
  The [runtime trace checks](../../scripts/runtime_traces/README.md#check-linked-stacks)
  independently distinguish deep calls that need new segments from tail
  loops that must finish without growing the stack.

## Frames, diagnostics and signals

- OTP fixed [delayed frame creation](https://www.erlang.org/doc/apps/compiler/notes.html#compiler-7-3-1),
  [literal function calls](https://github.com/erlang/otp/commit/d6509e377db65f2afd7394db2a5154e420dfd4dc)
  and [sharing calls with different frame sizes](https://github.com/erlang/otp/commit/85fd6185a059fee9acca2d54b307d88f3a5108ef).
  [Finch code generation tests](../../crates/finch-codegen/src/lower/stack/tests.rs)
  measure the deepest unchecked call path, including its caller. Unknown
  callees, recursive edges and oversized frames retain checked entries.
  [Recursive closures](../recursive_stacks.finch) check captured locals
  and return slots after suspension.
- [OTP-15871](https://www.erlang.org/doc/apps/erts/notes.html#erts-10-4-2)
  and [OTP-15184](https://www.erlang.org/doc/apps/erts/notes.html#erts-10-0-4)
  concerned nested tuple extraction and a saved map key. The
  [generated tuple test](../../crates/finchc/tests/erlang_stacks.rs)
  destructures 48 nested pairs in each of 1,024 callers after a yield.
  It checks every number and looks up the innermost string in a
  dictionary literal.
- [OTP-14847](https://www.erlang.org/doc/apps/erts/notes.html#erts-9-3)
  lost Unicode file names, [OTP-17712](https://www.erlang.org/doc/apps/erts/notes.html#erts-12-1-3)
  mishandled high line numbers and [#7356](https://github.com/erlang/otp/issues/7356)
  lost observable diagnostics to optimization. The
  [native trap test](../../crates/finchc/tests/erlang_stacks.rs) builds
  `雪.finch` in both profiles. After a yield 4,096 calls deep, identical
  preconditions must report line 65,537 near the leaf and 65,535 in
  the outer caller. Each failure must end in `SIGABRT`. The successful
  invocation must print `8390656`.
- [#11248](https://github.com/erlang/otp/issues/11248) and
  [OTP-20292](https://www.erlang.org/doc/apps/erts/notes.html#erts-17-1)
  concern alternate signal stacks smaller than the kernel minimum.
  Finch's [signal subscriptions](../../crates/finch-rt/src/scope/signals.rs)
  install handlers without requesting an alternate stack. The
  [runtime signal test](../../crates/finch-rt/tests/erlang_stacks.rs)
  waits for a task to reach `Parked` on a linked segment. A second task
  raises `SIGUSR1` on its own segment on the same worker. Only the
  registered timer wait may be interrupted. Both tasks check their
  local bytes, restored stack bounds and a fresh timer. Shutdown must
  release every stack.

## Nested terms and native calls

- [Encoding](https://www.erlang.org/doc/apps/erts/notes.html#erts-5-7-1),
  [comparison and hashing](https://www.erlang.org/doc/apps/erts/notes.html#erts-5-7-3)
  and [formatting](https://www.erlang.org/doc/apps/erts/notes.html#erts-5-8-4)
  once exhausted the native stack. A [missing pop](https://github.com/erlang/otp/commit/25c5b41d03a6e8c50ef223c34688f2e09d782b18)
  also broke comparisons on later fields.
  [erlang_terms.finch](erlang_terms.finch) keeps a sibling and a field
  pending at each of 4,096 levels. It distinguishes changes at the first
  leaf and the last outer field. An independently decoded copy must find
  the original dictionary key. JSON and debug text must match literal
  constructions, and a missing field at the leaf must report that key.
- [OTP-17804](https://www.erlang.org/doc/apps/erts/notes.html#erts-12-2)
  involved growing work stacks while encoding wide maps. The same test
  encodes and decodes a deep value alongside 8,192 other keys and checks
  each one independently of iteration order. This exercises growth at
  practical sizes. [Segment arithmetic tests](../../crates/finch-rt/src/sched/segments.rs)
  separately check size overflow without allocating enormous inputs.
- [OTP-16431](https://www.erlang.org/doc/apps/erts/notes.html#erts-11-0)
  and [OTP-17379](https://www.erlang.org/doc/apps/erts/notes.html#erts-11-2-2)
  concerned nested match specifications and underestimated depth.
  Finch has no ETS match compiler. Its [source nesting tests](../../crates/finchc/tests/compiler_diagnostics.rs)
  require `E0126` for excessive depth while accepting wide inputs. Its
  [iterative reader tests](../deep_codecs.finch) exercise 100,000 levels
  of data, including incomplete documents.
- [ERL-208](https://github.com/erlang/otp/issues/3519) concerned PCRE.
  Finch runs [Rust regex operations](../../crates/finch-rt/src/batteries/regex_rt.rs)
  on a [worker stack](../../crates/finch-rt/src/sched/native.rs).
  The term test calls the engine below live recursive frames, rejects
  unclosed groups, yields, checks a long failed match and verifies the
  last capture's byte range on a successful match. The callers check a
  sum on return.

## Limits of the comparison

BEAM's [heap meeting its process stack](https://www.erlang.org/doc/apps/erts/notes.html#erts-5-10-1-1),
[HiPE code purging](https://www.erlang.org/doc/apps/erts/notes.html#erts-8-1),
[VM trace frames](https://www.erlang.org/doc/apps/erts/notes.html#erts-16-0-3)
and [crash dump format](https://www.erlang.org/doc/apps/erts/notes.html#erts-12-2)
have no direct Finch equivalent. Finch links native frames at stable
addresses, stores managed objects separately and reports fatal
preconditions at a source location. These tests do not validate BEAM
stack walking, emulator flags, hot code loading, external term formats
or an OS profiler's ability to unwind across a segment switch.
