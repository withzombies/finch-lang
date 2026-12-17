# The C ABI and foreign stack bridge

*Exchanges 7, 30, 44–45, and 62–66.* A native library call crosses three
boundaries. The machine ABI determines how bits travel. An ownership
contract determines how long addresses remain usable. The scheduler
decides where the call runs. The [Rust crate bridge](interop.md) generates
the same kind of native wrapper as a hand-written C binding.

## A representative binding

Suppose a library exports a function counting lines in a byte span.

```c
int32_t count_lines(const uint8_t *data, size_t len, uint64_t *out);
```

Its contract promises that the function reads exactly the given span,
does not retain it, and initializes the output on status zero. A Finch
wrapper could expose
`func countLines(_ bytes: [UInt8]) -> Result<UInt64, NativeError>`.
An unverified `extern "C"` declaration belongs inside a trusted binding.
Safe application code sees a typed function without raw pointers.

```text
ForeignDecl {
    symbol, target_abi, parameter_layouts, return_layout,
    argument_ownership, result_ownership, error_mapping,
    execution: direct | blocking,
    affinity: unrestricted | creator_thread,
    callbacks: none | synchronous | registered
}
```

Restrict the first generator to fixed-width scalars, target-width lengths,
opaque handles, and borrowed read-only spans. Use an explicit shim for C
struct returns, varargs, or platform-dependent integer types. For a C
string API, ensure a terminator and define how to reject embedded zero.
A length-delimited call can preserve it.

## Direct call on a native stack

A generated thunk is specific to the C prototype. The common
`rt_ffi_call` entry takes a thunk address and a heap-owned argument record.
The record contains the input owner, pointer and length, uninitialized
output storage, and status. Do not expose the address of a Finch local.
For an empty span obey the C function's nullability contract.

1. Hold the input owner and prohibit mutation, buffer relocation, and
   demotion for the borrow. Choose a copy if exclusivity is unclear.
2. Register entry on the worker, pin the task, and save its continuation
   and stack bounds. Switch to a reserved native call stack or a safe
   region of the worker stack. Never overwrite a suspended scheduler frame.
3. Establish the target calling convention and stack alignment. The thunk
   unpacks arguments and performs the native call. Save the status and
   any required thread-local error information before another call.
4. Retire the foreign entry using the [monitor transitions](workers.md).
   Restore the Finch stack, task identity, and guard before returning to
   generated code. Read the output only when the status initializes it.
5. Release the borrow and owners on every path. Observe pending
   cancellation after restoring invariants. Dispose of a successful but
   unclaimed owned result through its wrapper destructor.

The first sequential executable already runs on the OS stack. This
trampoline becomes necessary when the runtime introduces smaller task
stacks. Batch chatty APIs such as per-row callbacks before optimizing
switch cost. Measure direct, batched, and blocking paths separately.

## Blocking calls and callbacks

Set the wrapper execution field to `blocking` for disk access, name
resolution, synchronous databases, or other long calls. Keep this in
binding metadata so Finch needs no additional keyword. Queue an owned
job on a bounded pool. If the queue is full, park the caller or report
admission failure. The job must own every input until it completes.
A job cancelled before dispatch can be removed and destroyed once.
After dispatch, wait for completion or use a documented native cancellation
operation. Never free a span just because the caller stopped waiting.

Treat unknown duration conservatively. A creator-thread handle cannot be
sent to an arbitrary pool worker. Use an affinity lane for its construction,
use, and destruction or decline the binding. A monitor can recover worker
capacity for an unexpected block. It cannot make an unsafe argument valid.

**Callbacks are deferred.** The original synchronous callback idea saved
the task guard, installed native stack bounds, entered Finch, then restored
the guard. That still leaves reentrancy, suspension, and borrowed memory.
A first experiment permits a checked non-parking callback on the same
thread, with stacked boundary records, no active exclusive alias to its
inputs, and errors translated to a C status before returning. Reject a
callback that can park while the foreign stack owns the continuation.

For callbacks from another thread, consider a retained registration
token, a message copied into the scheduler, and deregistration that
waits for in-flight invocations before releasing context. The
[Rust FFI guide on asynchronous callbacks](https://doc.rust-lang.org/nomicon/ffi.html#asynchronous-callbacks)
describes the lifetime problem. A raw task pointer is insufficient.
Disallow exceptions, Rust panic unwinds, and nonlocal jumps across a
Finch frame.

## Test library

Use a tiny native fixture that can block until signalled, fail without
writing output, invoke a synchronous callback twice, or return an owned
handle. Test zero-length spans, embedded zeros, refusal of a retaining
borrow, late cancellation, guard restoration after nested entry, and
exactly one result destruction. Callbacks should fail binding validation
until the corresponding runtime path exists.
