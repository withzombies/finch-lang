# Cancellation-safe scoped operations

**Decision.** Use `scoped` with a body followed by a labeled `onExit:`
block. The body produces the value. Once armed, the exit action runs
exactly once before the operation returns or propagates cancellation.
If acquisition is cancelled before handoff, the acquiring function
owns any partial cleanup.

```finch
return scoped {
    handle(request)
} onExit: {
    metrics.countFinished()
}
```

Assume a bounded, infallible update to a local counter. If the handler
parks and its task is cancelled, the counter still advances. A handler
returning an ordinary `.err` also counts once.

## Where scoped comes from

`scoped` is a compiler-supported standard library function. The call
uses [multiple trailing closures](calls.md#defaults-and-trailing-closures).
`onExit` is an argument label. Neither name is a keyword. Without
`acquire:` all arguments are trailing blocks, so omit the parentheses.
Both forms come from the [Finch prelude](prelude.md). Every file can
call them without an import. Their external labels distinguish them.

```finch
pub func scoped<T>(_ body: () -> T, onExit: () -> Void) -> T
pub func scoped<R, T>(acquire: () -> R, _ body: (R) -> T,
                      onExit: (R) -> Void) -> T
```

The compiler supplies the [cleanup paths](mir.md#scoped-operations).
Calling `body()` and then `onExit()` in an ordinary function would leave
the second call unreachable on cancellation.

Resolve the name and labels before recognizing the declaration. A
function such as `tools.scoped` gets ordinary call semantics. If a
local declaration with matching labels would silently replace the
prelude operation, diagnose the ambiguous call and show both declarations.
An unrelated name such as `let scoped = true` remains legal.

### Passing scoped as a function

Prefer a direct call in application code. A library author might run
one cancellation test against both the standard operation and a tracing
wrapper. Here the test accepts either operation with `T` fixed to `Void`.

```finch
func exercise(_ run: (() -> Void, () -> Void) -> Void) {
    run({ waitForEvent() }, { metrics.countFinished() })
}

let plain: (() -> Void, () -> Void) -> Void = scoped(_:onExit:)
exercise(plain)
exercise(tracedScope)
```

Assume `tracedScope` records entry and forwards both arguments to
`scoped`. Use the same bounded counter as above. Cancel each test
while the body waits. Expect one increment per test.

Preserve the selected declaration and the exit argument's position
through aliases and [forwarding helpers](closures.md#compiler-checks).
Check every possible target. If any target requires a bounded exit
action, verify the supplied callback at that position. Reject passing
the operation into storage or code that would lose this obligation.
The ordinary function type alone cannot establish safety.

**Reject** replacing the counter update with `waitForEvent()` in
the second argument. That call can park. The same operation is fine
in the first argument. A wrapper must itself arrange cleanup by calling
`scoped`. Matching the signature alone supplies no cleanup guarantee.

## Results and cancellation take different paths

A dispatcher can inspect both ordinary outcomes of a handler.

```finch
func dispatch(_ request: Request) -> Response {
    let result = handle(request)
    return match result {
        case let .ok(response) => addHeaders(response)
        case let .err(reason) => errorResponse(reason)
    }
}
```

[Cancellation](parallel.md) while parked inside `handle` can skip the
match entirely. That is fine for headers nobody will receive. A trace
still needs to end. Put the response decision in the body and the
mandatory action in [the tracing helper](patterns-application.md#middleware).

A `return` or [postfix `?`](errors.md#lowering-propagation) inside the
body returns from that closure. Preserve its value, including an
ordinary `.err`, through cleanup. The caller decides whether to
propagate it. The exit action returns `Void` and cannot replace the
outcome or suppress cancellation.

## Acquiring a resource

Pass an acquisition function with `acquire:` when cleanup depends on
obtaining a resource. Here is the inside of a waiting semaphore helper.

```finch
impl Semaphore {
    func withPermit<T>(_ work: () -> T) -> T {
        return scoped(acquire: self.acquire) {
            work()
        } onExit: {
            self.release()
        }
    }
}
```

Here `acquire:` is the label declared by `scoped`. The semaphore
supplies a method named `acquire` that waits for a permit and returns
`Void`. For this case the proposed convention is to omit the unit
parameter in both blocks. The caller writes
`gate.withPermit { loadPage() }`.
**Reject** `acquire: self.acquire()`. Calling the method during argument
evaluation would leave a gap before cleanup is armed and pass `Void`
where a function is required.

When acquisition produces a value, bind it in each block that needs it.
For example, assume a tracer that always returns a local span handle.

```finch
return scoped(acquire: tracer.startSpan) { span in
    span.record(request.id)
    return handle(request)
} onExit: { span in
    span.finish()
}
```

The [middleware example](patterns-application.md#middleware) uses
`trace.startSpan` for the same purpose. Its type is `() -> Span`,
so `R` is `Span`. Acquire once. Both bindings refer to the same span.
A class preserves identity. A struct follows its value semantics. Keep the
acquired value alive through cleanup. A body-local variable is invisible
to the exit block. An ordinary alias cannot delay this action, though
it can delay [final release](resources.md#when-cleanup-happens).

### Cancelled after a grant but before resuming

```finch
let page = gate.withPermit {
    fetchPage(id)
}?
```

The gate has one permit. A and B are waiting, in that order. The
previous holder releases it. The gate assigns the permit to A and
makes A runnable. Now cancel A before its next instruction.

**Decision.** For [mutexes](sync.md#task-owned-mutual-exclusion) and
[semaphores](sync.md#semaphore-handoff), assignment commits the grant.
The wait record holds it for A. When A resumes, it arms cleanup before
checking cancellation, skips `fetchPage` and releases exactly once.
B can now acquire the permit. A propagates cancellation. No caller
code is needed to recover the grant.

Cancellation requests remain immediate. The wait is cancellable up
to assignment. Once committed, the grant travels with the waiter until
cleanup takes responsibility. Check for cancellation before entering
the body even when acquisition completed without parking.

A revocable reservation could let B proceed sooner if A is slow to run.
It would also require the gate to arbitrate revocation against acceptance
and keep A's stale wake from claiming a reassigned permit. Accept the
scheduling delay to keep a single release path. See [how other runtimes
handle this race](comparisons.md#acquisition-can-win-before-the-caller-resumes).

| When cancellation wins or is observed | Who owes cleanup? | Does the work start? |
| --- | --- | --- |
| Withdrawal wins while A is queued | A owes no release. The gate can grant directly to B. | No |
| A has the grant but has yet to resume | The wait record holds A's grant until A resumes and arms the exit action. | No |
| After arming, at the check before body entry | A's exit action releases exactly once. | No |
| After the body starts | A's exit action releases after dependent work drains. | Work may already have had effects. |

The gate serializes withdrawal and grant under the same queue lock.
The scheduler can coalesce wakes, but it must preserve both the
grant and the pending cancellation. A timer or cancelling sibling
can request cancellation. Neither gets to release A's committed grant.

### Where a custom acquiring function takes responsibility

`scoped` can protect a value once `acquire` returns it. If a library
opens a file and then waits for a header before returning, cancellation
during that read is still inside the library. The library must own the
file through ARC or an inner scoped operation during the wait. The
outer `onExit` has no value yet. Masking the whole acquisition would
make the header wait uncancellable.

For a [pool checkout](sync.md#checking-out-a-connection), a committed
reply slot owns the connection until adoption. Cancellation after
pairing requires adopting and dropping that claim even if application
code never runs. After delivery, surviving aliases keep the lease.
The generic rule is that some owner always owes cleanup. The type of
resource determines how that owner discharges it.

### Fallible acquisition

**Decision.** Keep `scoped(acquire:)` generic. Every normal return
from `acquire` arms `onExit` with the original value, including `nil`,
`.err(reason)` and custom enum cases. The body receives the same value
if it runs. The library decides whether to start the caller's work and
whether there is anything to release.

Cancellation before [handoff](#cancelled-after-a-grant-but-before-resuming)
runs neither block. Cancellation observed after handoff at the body
entry check skips the body and runs `onExit` once.

#### A busy semaphore

The private `tryAcquire` returns a decision immediately.

```finch
enum PermitAttempt {
    case granted
    case busy
}

impl Semaphore {
    func tryWithPermit<T>(_ work: () -> T) -> T? {
        return scoped(acquire: self.tryAcquire) { attempt in
            match attempt {
                case .granted => .some(work())
                case .busy => nil
            }
        } onExit: { attempt in
            match attempt {
                case .granted => self.release()
                case .busy => ()
            }
        }
    }
}
```

On `.busy` the internal body returns `nil` without calling `work`. The
exit action sees `.busy` and leaves the existing holder's permit alone.
On `.granted` the exit action releases the permit even if cancellation
prevents `work` from starting.

#### A typed acquisition error

Assume `gate.enter()` returns `Result<Ticket, GateError>`, `gate.leave`
is bounded and infallible, and `work` returns `Result<T, GateError>`.

```finch
return scoped(acquire: gate.enter) { attempt in
    let ticket = attempt?
    return work(ticket)
} onExit: { attempt in
    match attempt {
        case let .ok(ticket) => gate.leave(ticket)
        case .err(_) => ()
    }
}
```

If acquisition fails, `attempt?` returns the error from the body
closure. The exit action sees `.err` and releases nothing. If `work`
fails, the exit action still sees `.ok(ticket)` and releases the ticket.
The two failures can produce identical errors for the caller while
requiring different cleanup.

**Reject** `gate.leave(attempt)` here. The parameter requires a
`Ticket` and `attempt` still contains the whole `Result`.

#### What callers observe

For [`tryWithPermit`](sync.md#semaphore-handoff), let the work return
`Result<Profile, FetchError>`.

| Event | Caller receives | Work calls | Releases |
| --- | --- | --- | --- |
| Gate busy | `nil` | 0 | 0 |
| Work succeeds | `.some(.ok(profile))` | 1 | 1 |
| Work fails | `.some(.err(reason))` | 1 | 1 |
| Cancelled after grant, before body | Cancellation | 0 | 1 |

Observe the same distinction if the work returns an optional. An
admitted `nil` is `.some(nil)`. The outer `nil` means busy.

A [pool checkout](sync.md#checking-out-a-connection) needs no exit
action. Returning a connection copies a strong reference to the caller.
Reissuing it to someone else in `onExit` would violate exclusivity.

## A circuit breaker in pure Finch

The application supplies a request.

```finch
let result = breaker.withAdmission {
    fetchProfile(id)
}
```

Assume a breaker that rejects calls while open, then permits one test
call after a cooldown. Healthy traffic bypasses the recovery gate.
The library explicitly maps `Result<Profile, FetchError>` into
`Result<Profile, BreakerError<FetchError>>`. It decides which failures
count against the service. Cancellation remains separate.

The recovery branch uses a gate with one permit.

```finch
let attempt = recovery.tryWithPermit {
    probeIfStillDue(work)
}
guard let attempt else { return .err(.open) }
return attempt
```

A busy gate returns `nil`. An admitted call returns `.some` around its
result, including a returned `.err`. Recheck eligibility under a short
state lock after acquiring the permit. Hold only the permit across I/O.
Record the outcome under the lock if the generation still matches.
A late success cannot close a newly reopened breaker.

| Event | Required behavior |
| --- | --- |
| Busy gate | Skip the user request and release nothing. |
| Cancelled after admission, before the body | Release the permit without calling the user. |
| Probe succeeds | Record recovery and release the permit. |
| Counted failure | Reopen for the cooldown and release the permit. |
| Cancelled before recording | Allow a later attempt. Count no remote failure. |
| Cancelled after recording | Preserve the recorded decision. Release once. |

The permit itself represents the active probe. A second persistent
`probing` flag could strand the breaker if cancellation skipped its
reset. Keep the state lock out of `onExit` because it may park.

### Why use an operation boundary?

- A private [RAII guard](resources.md#user-defined-cleanup) works only
  if its final release coincides with operation exit. A saved alias or
  cycle can delay that release.
- A dedicated permit helper is convenient for callers. Building it on
  `scoped` gives tracing and synchronization libraries the same guarantee.
- A clock alone can limit probe frequency. A slow previous probe may
  still be active when the next cooldown ends.

Putting the main block first keeps it in the same position as in
`withPermit`. A three-block form would put setup there. Pairing two
named functions in parentheses would put inline cleanup above the work.

## What the compiler and runtime supply

Lower [MIR cleanup paths](mir.md#scoped-operations) for the two call
shapes. Keep both trailing closures on the calling task.

1. Prepare the arguments and captures in source order. Without
   acquisition, arm cleanup on entry. With acquisition, keep waits
   cancellable. The owner must undo a partial acquisition on cancellation.
2. On normal return, arm cleanup before observing cancellation.
   Mask only that short handoff. If cancellation is pending, skip the
   body and proceed to cleanup. Never mask the application body.
3. Preserve the outcome. Drain dependent children before releasing
   anything they can still access. Never hold a lock they need while
   draining. Unwind nested operations from innermost to outermost.
4. Run each armed action once with cancellation masked. Release its
   captures and resume the pending result or cancellation.

Require bounded, infallible exit actions that cannot park. **Reject**
a network flush in `onExit`, even through a helper. Keep a fallible
commit in the ordinary body. Hand slow retirement to a supervised
owner through a reserved slot. The [compiler checks](#checking-exit-actions)
apply across module boundaries and calls through traits.

A local release cannot undo a remote side effect. A fatal trap or
process exit has no cleanup guarantee. A [foreign call](workers.md)
that never returns can delay cleanup indefinitely.

**Tests.** Cancel before handoff, immediately afterwards, while parked
and on either side of recording. Count admissions, user calls, outcomes
and releases separately. Require one release per acquired permit, zero
for refusal, and at most one active probe. Race a late result against a
new generation. Repeat with a body returning an error through `?`.

## Checking exit actions

**Decision.** Infer whether an exit action is safe at compile time.
Follow every reachable call in the `onExit` block of prelude `scoped`.
Reject application code that can park, block a worker, start a child,
propagate a failure or perform work without a proven bound. An infinite
loop can run forever without waiting for I/O. Apply the same checks to
[`Drop` hooks](resources.md#user-defined-cleanup).

Keep ordinary functions colorless. The same helper can be legal in
the body and rejected in cleanup. No annotation is required.

### Checking a helper across modules

```finch
func finish(_ span: Span) {
    span.finish()
}

return scoped(acquire: trace.startSpan) { span in
    handle(request)
} onExit: { span in
    finish(span)
}
```

Assume `Span.finish` marks the span complete in a preallocated local
record. Accept the helper and finish the span exactly once, including
when `handle` parks and is cancelled. The body remains free to wait.
If the tracing library changes `finish` to flush a socket, reject the
exit action even when the socket happens to be writable in every test.

```text
error: exit action can suspend
  onExit calls finish
  finish calls Span.flush
  Span.flush waits for a socket write
```

Move a required flush into ordinary code where it can report an error.
For best-effort tracing, let a supervised writer consume records later.
Finishing a span must still have a bounded path if the writer is slow.

| Call inside `onExit` | Compiler check |
| --- | --- |
| Direct helper, including an import | Use its checked [module summary](compiler.md#separate-compilation-and-incremental-builds). |
| Concrete trait method | Check the selected implementation, including any default and its calls through `self`. |
| Closure with known targets | Require every possible target to pass. A `() -> Void` type alone proves nothing. |
| Open trait or unknown callback | Reject because the compiler cannot verify every possible target. |
| Foreign operation | Require an audited, bounded, nonblocking contract. A direct calling convention alone is insufficient. |

Check every branch, including implicit calls. Reject loops and recursion
without a proven bound, even if they never park. Replacing a field
can release the last reference to an object and run its cleanup.
A proof about the handwritten calls alone misses that path. This checks
a bound on work, without promising a wall-clock deadline.

### What the runtime can do during cleanup

**Decision.** An audited runtime primitive such as [mutex unlock](sync.md#task-owned-mutual-exclusion)
or semaphore release may synchronize with another worker to update
its internal queue. If that worker was preempted while holding the
queue lock, release can stall until it runs again. We assume the
holder makes progress. Keep the work inside the lock bounded and
free of user callbacks, I/O and task suspension. Never wait for the
next owner to run before returning from release.

Recognize each trusted operation by declaration identity and review
its contended path. Calling an ordinary blocking helper `unlock` or
placing it in the standard library grants no exemption. A slow
retirement path needs reserved capacity so cleanup never waits for
queue space.

### When an assignment releases a collection

Suppose `loadSubscriptions()` returns an array of arbitrary length
holding the last references to distinct [subscriptions](resources.md#user-defined-cleanup).

```finch
var subscriptions = loadSubscriptions()
var finished = false
scoped {
    subscriptions = []
} onExit: {
    finished = true
}
```

On normal completion every subscription has been disabled and
`finished` is true. Ordinary [ARC destruction](memory.md) can take
time proportional to the number of elements.

**Reject** moving `subscriptions = []` into `onExit` if the compiler
cannot bound that release. Each hook may be cheap while the number
of hooks is unknown. The same check applies inside a `Drop` hook.
Accept a release with a proven bound and verified cleanup throughout.
Preserve the timing of observable hooks even when deferring storage
reclamation.

### Why an open trait is insufficient

```finch
trait Finishable {
    func finish()
}

func run<T: Finishable>(_ item: T, _ work: () -> Void) {
    scoped {
        work()
    } onExit: {
        item.finish()
    }
}
```

**Reject** `item.finish()` in this exit action. A `Finishable`
implementation could write over the network. Check `run` using its
declared bounds even if every current caller passes a local span.
The same limitation applies to `any Finishable`. A default method
alone gives no guarantee because an implementation can replace it.

A concrete `Span` can implement `Finishable` and still pass the check
when the compiler can verify its selected method. Defer an explicit
trait guarantee until real examples justify the additional contract.

Use runtime checks for accidental parking in trusted primitives as a
diagnostic. The compiler must reach the same decision in debug and
optimized builds, independent of inlining. See [compiler precedents](comparisons.md#checking-restricted-call-paths).
