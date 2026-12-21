# Go stack regressions in Finch

Go formerly split stacks at calls. [Go 1.25 grows a goroutine stack by
copying it](https://github.com/golang/go/blob/go1.25.0/src/runtime/stack.go#L895-L950).
[Finch links guarded segments](../../guide/src/green-threads.md#deep-inputs-and-the-call-stack)
and keeps old frames at stable addresses. A caller can still lose an
argument, reply or cleanup if its segment is reused too soon.

The review screened 335 Go issue titles and 267 commit subjects for stack
growth, shrinking, splitting, guards and related failures. These include
backports, proposals and performance reports. The cases below group the
transferable failure modes. Each checks an observable Finch result.

## Run the cases

From the repository root, use a matching compiler and runtime. Each
Finch program checks its own results with `precondition`.

```sh
for file in stress/stacks/go_*.finch; do
    target/release/finchc run "$file" --release --no-cache \
        --runtime-lib "$PWD/target/release/libfinch_rt.a" -- --heavy
done
cargo test --locked --release -p finch-rt --test go_stacks
```

| Case | Default | With `--heavy` |
| --- | --- | --- |
| `go_abi` | Depth 1,024 and 1,023 | Depth 8,192 and 8,191 |
| `go_callbacks` | 256 requests | 2,048 requests |
| `go_deferred` | 3,072 releases | 24,576 releases |
| `go_roots` | 17 cycles | 129 cycles |

## Entry checks and argument passing

- [Nested closures ran out of unchecked stack](https://github.com/golang/go/issues/3085).
  The [Go linker check](https://github.com/golang/go/commit/d9fd11443ca0a6e421cb8f68b533eb2af136e81f)
  found chains where outgoing calls exceeded the reserve. The
  [Finch code generator tests](../../crates/finch-codegen/src/lower/stack/tests.rs)
  count the caller and deepest unchecked path and retain checks on cycles,
  indirect calls and oversized frames.
- [Go reserves argument spill space for the growth path][go-abi].
  Finch passes a [packet through an adapter](../../crates/finch-codegen/src/lower/stack.rs).
  [go_abi.finch](go_abi.finch) calls a bound method with all 32 parameters
  and a receiver. Rotating ten doubles and eight integers exercises both
  register banks and stack arguments. Two closures share a counter. Two
  initially identical array arguments must diverge on mutation. Each
  task checks its own floating-point return against a closed-form sum.
- Go has had to [allow for guard space](https://github.com/golang/go/commit/7387121ddb43e20c3d4c01cea548ddbcdc1d3945)
  and [grow enough for a large incoming frame](https://github.com/golang/go/commit/b1760f3a27ed9a0e99599bf028b2b48403f8c3fc).
  The [segment tests](../../crates/finch-rt/src/sched/segments.rs) check
  both sides of the reserve and size overflow. [go_stacks.rs](../../crates/finch-rt/tests/go_stacks.rs)
  forces the large path. Eight tasks on one worker each keep a 192 KiB
  array on a dedicated segment, beyond an ordinary 128 KiB segment.

## Repeated growth, callbacks and waits

- [Hot splits](https://github.com/golang/go/issues/8030) depended on
  [small frame layout changes](https://github.com/golang/go/issues/4910).
  Go's [growth tests](https://github.com/golang/go/blob/go1.25.0/src/runtime/stack_test.go#L146-L237)
  vary recursion depth and run callbacks. [go_callbacks.finch](go_callbacks.finch)
  sweeps depths 256 through 383 on two clients. Each callee updates its
  caller's own binding. A leaf callback compresses a message, starts a
  child to decode it and calls a service that updates a dictionary. It
  checks the previous value per client and the entire returned record.
  The segment tests separately count mappings across 10,000 repeated
  crossings. There is no timing threshold.
- [Writing through a waiting receiver's stack](https://github.com/golang/go/issues/11116)
  and [moving a stack during handoff](https://github.com/golang/go/issues/40641)
  made ownership of receive slots critical. Go also [removed stack
  pointers from park callbacks](https://github.com/golang/go/commit/8fb182d0203c90ca04a04d83d37a24960012a3cc).
  The [Finch service owner](../../crates/finch-rt/src/sync/service/typed.rs)
  sends an owned reply. Only the waiting client writes its result slot.
  The [cancelled service call test](../../crates/finch-rt/tests/sync_and_scopes.rs)
  also lets the client retire that frame before the server finishes.
- Go fixed [native-call argument liveness](https://github.com/golang/go/commit/f6bff1d587c3523d2d1b98f0737a922ac9b5becc)
  and [saved frame pointers](https://github.com/golang/go/issues/18174).
  In the large-frame test, a synchronous Rust call on the worker stack
  edits the borrowed array. The task then parks or yields. It checks
  every byte, the native status and restored stack bounds at each return.
  Shutdown must release every mapping. The [arm64](../../crates/finch-rt/src/sched/context_arm64.rs)
  and [x64](../../crates/finch-rt/src/sched/context_x64.rs) tests check
  register preservation and [native call alignment](https://github.com/golang/go/issues/14384).

## Live and retired references

- A [wrong liveness lookup](https://github.com/golang/go/commit/cfb347fc0a431da6a42d89a802e19e414041ada5)
  can lose references live only during a call. Conversely, [a retired
  argument can appear live during exit](https://github.com/golang/go/issues/82917).
  Like Go's [deferred argument](https://github.com/golang/go/blob/go1.25.0/src/runtime/stack_test.go#L239-L289)
  and [closure liveness](https://github.com/golang/go/blob/go1.25.0/src/runtime/stack_test.go#L867-L875)
  tests, [go_deferred.finch](go_deferred.finch) keeps one acquisition per
  pending exit. Weak observers check every label after a timer wait.
  Each exit checks both neighbors. The younger acquisition must have
  expired and the older one must still be live. Success, a propagated
  error and cancellation must each release in reverse order, invalidating
  each weak reference before `Drop`. The next run reuses those observers.
- A [split during collection](https://github.com/golang/go/commit/370276a3e58c4794e1d604961274859fc6fc2501)
  complicated Go's stack inspection. Finch uses ARC and
  [trial deletion of idle actors](../../crates/finch-rt/src/arc/actors.rs).
  In [go_roots.finch](go_roots.finch), a frame every 64 calls holds the
  only client of a self-linked actor. At the bottom a child collects its
  own discarded cycle. Every earlier actor must still answer, then its
  ticket must be released once after the owning frame returns.

## Scope of the comparison

[The exact site of a stack extension depends on the build](https://github.com/golang/go/issues/48297).
The programs vary the depth or keep many frames live. They do not force
every possible call site to split. The Rust test forces the segment
size and transition directly. Native recursion outside checked Finch
entries still has to fit its chosen stack.

Finch has no moving stack, Go stack maps, `panic` recovery, asynchronous
[SIGPROF stack walk](https://github.com/golang/go/issues/12932) or
cgo callback into user code. [Finch and Rust each call their own
closures](../../guide/src/rust-closures.md).
The tests check local ownership and return paths. They cannot reproduce
Go's pointer relocation, collector barriers or profiler output.
[Windows callback conventions](https://github.com/golang/go/issues/10406),
[OpenBSD mapping flags](https://github.com/golang/go/issues/26142),
32-bit and WebAssembly targets are outside Finch's supported platforms.

[go-abi]: https://github.com/golang/go/blob/go1.25.0/src/cmd/compile/abi-internal.md#L310-L317
