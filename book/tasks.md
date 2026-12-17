# Starting green threads and joining them

*Surface and lowering proposals from exchanges 23–29, 58–59, and 61.*
A task is a green thread with a scope, an outcome, and cancellation
state. The first line of application code already runs in a root task.
A regular call runs on the same task even if it parks. A separate task
starts only at a concurrency operation.

## Choose the lifetime at the call site

```finch
let profile = fetchProfile(for: id)
let orders = fetchOrders(for: id)
```

Assume these calls produce plain values. The second starts after the first
returns. To overlap them,
change just the bindings.

```finch
par let profile = fetchProfile(for: id)
par let orders = fetchOrders(for: id)
return Dashboard(profile: profile, orders: orders)
```

Each declaration creates a runnable child. There is no guarantee it
gets CPU time before the next declaration. The constructor reads
`profile` first. It waits only as needed. `orders` can already be ready.
In contrast, `par let orders = fetchOrders(for: profile.id)` reads
`profile` while evaluating an argument and therefore waits before starting
the second child. A diagnostic can point out this dependency.

A result needed only for its side effect still needs a join. For the
direct-call proposal, a `Void` binding is a completion token when used
with explicit discard.

```finch
par let saved = writeAudit(event)
let response = render(model)
_ = saved
return response
```

A bare unused binding can be cancelled at block exit. Diagnose an
unread binding, especially one relied on for a side effect. Never silently
turn it into detached work.

## Dynamic children and long-lived work

Use `par let` for a known set of calls. For an input-driven set, use
the [prelude function](prelude.md#two-kinds-of-scope) `withScope`.
The method `scope.spawn` takes a closure returning `Void`.
The scope bounds its lifetime. There is no detached operation or
public task handle. A [cancellation handle](#cancelling-one-operation)
can request that a particular operation stop.

```finch
func serve(listener: Listener, metrics: Metrics) {
    withScope { service in
        service.spawn { flushPeriodically(metrics) }
        while let socket = listener.accept() {
            service.spawn { serveOne(socket) }
        }
    }
}
```

Assume this listener handles errors internally and returns `nil` on
shutdown. The helper `serveOne(_ socket: Socket)` handles per-request
failures locally. The scope itself cannot be returned, stored, or
captured by a child.

Each child captures a copy of a [shareable socket handle](resources.md#sharing-a-socket).
The parent releases its claim at the end of the iteration. The
connection stays alive for the child. Bound simultaneous requests
with a permit acquired before accepting or spawning. Release it on
child cleanup or if the scope closes before admission. Start the
flusher in the service scope, never inside the loop.
If the loop ends, the scope cancels and joins outstanding work. A graceful
shutdown variant should stop admission and explicitly wait for requests
up to a deadline before cancelling stragglers.

With [`tasks.withTimeout`](patterns-reliability.md#a-timeout-stays-on-the-calling-task),
the caller enters a nested scope on its current task. The body
and timer race to publish first. Keep a result published before a
delayed timer fires, even past the deadline. If the timer wins, cancel
only the timed subtree and return `.err(.expired)`. Drain the subtree
before returning either outcome.
A failure from the body becomes `.err(.operation(reason))`.
Ancestor cancellation propagates even during cleanup.

For actor-style isolation use [`Service<State>`](state.md#a-service-with-a-private-owner).
The scope starts one child with `scope.serve` and drains it on exit.
The child runs each submitted closure against its own private state.

See [concurrent work without manual channels](flows.md) for
`parMap` with an optional limit and completion-order results,
and `tasks.parRace` with first completion,
cancellation of losers, and a mandatory drain. A race needs an outcome
policy so a later loser cannot overwrite the winner. Both operations
can use the same registration and wake primitives.

## Task limits and runtime exhaustion

**Decision.** An explicit limit can make the caller wait or report
overload before starting work. A [bounded map](flows.md#choosing-a-parallelism-limit)
waits for capacity. A server can instead use a
[nonblocking permit attempt](scoped.md#a-busy-semaphore) to refuse a request.

```finch
enum AdmissionError {
    case busy
}

func serveBatch(_ gate: Semaphore) -> Result<Int, AdmissionError> {
    let count = gate.tryWithPermit { processBatch() }
    guard let count else { return .err(.busy) }
    return .ok(count)
}
```

Assume `processBatch()` returns an `Int` after its children finish.
When all permits are taken, expect `.err(.busy)` and no batch work.
With a free permit and three processed items, expect `.ok(3)`.

Ordinary `par let` and `scope.spawn` have no overload result. If the
scope closes during admission, discard the unstarted work and drain
registered children under the existing cancellation or failure rules.
If the runtime cannot allocate essential task storage and cannot
recover, terminate the process. As for a [fatal trap](values.md),
cleanup is not guaranteed. Waiting indefinitely for another task to
exit can deadlock if that task needs the new child to make progress.

**Reject** `scope.spawn { processOne() }?` when `processOne()` returns
`Void`. Spawn has no `Result` for `?` to propagate. Check an explicit
budget before spawning if the application must handle overload.

## Cancelling one operation

**Decision.** Give an operation on the current task a nested
cancellation boundary, like [a timeout](patterns-reliability.md#a-timeout-stays-on-the-calling-task).
Another task can request cancellation through a shareable library
handle. The body can use task-local resources and mutable captures.
Only explicitly launched children cross a task boundary.

```finch
pub enum CancellationError<E> {
    case cancelled
    case operation(E)
}

pub func withCancellation<T, E>(_ stop: Cancellation, _ body: () -> Result<T, E>)
    -> Result<T, CancellationError<E>>
```

Assume `fetchProfile` returns `Result<Profile, FetchError>`.

```finch
import tasks

let stop = tasks.Cancellation()
let reply = tasks.withCancellation(stop) { fetchProfile(42) }
match reply {
    case let .ok(profile) => display(profile)
    case .err(.cancelled) => clearProgress()
    case let .err(.operation(reason)) => showError(reason)
}
```

For the cancellation case, give another task a copy of `stop` before
the call. If it cancels the parked fetch, expect `clearProgress()`
after cleanup. A failure returned by the fetch itself uses
`.operation`, even if its own error is named `.cancelled`. One `?`
on the wrapper propagates either case when the enclosing error type
matches. For an infallible body use `.ok(value)` and an expected
`Result<T, CancellationError<Never>>`.

**Reject** `tasks.withCancellation(stop) { 42 }`. The body must return
a `Result`. Also reject a match that handles success and operation
failure but omits local cancellation without a fallback.

### Keeping other work running

A test harness pauses two fetches and signals when to cancel one.

```finch
import tasks

let stop = tasks.Cancellation()
withScope { scope in
    scope.spawn {
        _ = tasks.withCancellation(stop) { fetchProfile(42) }
        recordFinished(42)
    }
    scope.spawn {
        _ = fetchProfile(43)
        recordFinished(43)
    }
    waitUntilBothReadsPark()
    stop.cancel()
    waitForBothReports()
}
```

Expect the wait for 42 to wake and clean up. Record its completion
after the cancelled operation drains its children.
The test supplies data to 43, which finishes normally. The handle
cannot end the enclosing task or join it. **Reject** capturing
`scope` in either child. Only the cancellation handle crosses here.

Calling `cancel()` requests interruption at the next cooperative
check. It can return before cleanup finishes. The matching boundary
cancels and drains its children before returning `.err(.cancelled)`.
Ancestor cancellation still propagates, including during the drain.
If an outer timeout wins, control unwinds to that timeout. Only it
reports `.expired`. A blocking foreign call can delay the drain indefinitely.

### Cancelling several operations together

**Decision.** Copies of a `tasks.Cancellation` handle share one
permanent cancellation state. The first `cancel()` requests cancellation
of every pending operation registered with that handle. Repeated calls
are harmless, including concurrent calls through different copies.
Each operation drains its own children and returns independently.

```finch
import tasks

let stop = tasks.Cancellation()
let alias = stop
withScope { scope in
    scope.spawn {
        let a = tasks.withCancellation(stop) { fetchProfile(42) }
        report(42, a)
    }
    scope.spawn {
        let b = tasks.withCancellation(alias) { fetchProfile(43) }
        report(43, b)
    }
    waitUntilBothReadsPark()
    alias.cancel()
    stop.cancel()
    waitForBothReports()
}
let later = tasks.withCancellation(stop) { fetchProfile(44) }
```

Expect two reports of `.err(.cancelled)` in either order. The later
call returns the same error without starting fetch 44. **Reject**
`stop.reset()`. Create a fresh handle for replacement work so that
a delayed request through an old copy cannot cancel it.

Serialize registration, result publication and cancellation for a
handle. A new operation either registers before cancellation and
receives the request or observes cancellation on entry and skips its
body. A result already published wins for that operation, even while
it drains. Other pending operations still receive cancellation.
Retire registrations on every exit. Wake tasks outside the handle's
lock and keep each registration alive until outstanding wakes retire.
See [other runtimes](comparisons.md#cancelling-an-operation).

## Runtime records and lowering

```text
Scope  = parent, admission, children, live_count, first_error,
         cancelled, deadline, waiters
Child  = scope_ref, entry_thunk, captures, outcome, join_waiter
Task   = context, stack, current_scope, wait_registration, collector,
         pending_scope_interrupts
Outcome = Pending | Value(T) | Propagated(E) | Cancelled
```

A child declared with `?` signals [immediate sibling cancellation](errors.md#propagation-in-parallel-work)
on failure. Its final outcome is `Propagated(E)`. Without `?`, both
result variants use `Value(T)`.

Keep child-visible records off the parent's stack. The scope owns each
registered child until its outcome is taken or discarded. The running
child holds a scope reference. On completion unlink the running reference
to break the ownership cycle. Wait registrations hold stable references
until retired. A worker executing a task also owns its context until the
scheduler has switched off that stack. If the scope discards a transferred
result without joining it individually, its cleanup must adopt the result
before dropping it, just like an abandoned channel message.

```text
group = rt_scope_begin(parent)
left  = prepare_box(fetchProfile, id)
rt_scope_spawn(group, left)
right = prepare_box(fetchOrders, id)
rt_scope_spawn(group, right)
p = rt_task_join(group, left)   or branch to cleanup
o = rt_task_join(group, right)  or branch to cleanup
pending = Dashboard(p, o)
cleanup:
    close admission and record a propagated parent error if first
    rt_scope_cancel(group)      // unfinished children only
    rt_scope_drain(group)       // wait for live_count == 0
    resolve outcome and release unused slots
    run exit actions, release remaining locals, propagate outcome
```

- **Start.** Evaluate arguments once. Allocate a private task box and
  prepare captures using the [handoff rules](handoff.md). Under the scope
  lock either reject admission to a closed scope and clean up the box,
  or register the child and increment the count before enqueue. A rejected second spawn
  still drains the first. A cancelled child that never entered user code
  still owns its captures.
- **Run.** A generated thunk takes the captures and invokes the ordinary
  function. Parent and child propagation use the same scope lock.
  The first signal sets `first_error` to the parent or a child identity,
  closes admission and marks unfinished children other than the signalling
  child for cancellation. A winning child also records an interruption
  for the parent targeting this scope. Release the lock and wake affected
  waiters, including the interrupted parent. Later signals during cleanup
  contribute diagnostics only. Never wait for a join to trigger this step.
- **Finish.** Signalling failure does not make the child terminal. Keep
  the error payload private until the [handoff rules](handoff.md) permit
  publication. Finish cleanup, drain the local collector, and return to
  the scheduler. Publish the outcome under synchronization, decrement
  the live count once, and wake waiters. Preserve the first failure even
  if another child finishes cleanup sooner.
- **Join.** Under the same synchronization check for a completed result,
  sibling failure, or cancellation. Otherwise register a waiter and use
  the [parking rules](scheduler.md). Recheck on wake. The parent may
  first read a binding on either arm of a branch. A merged read joins
  only on paths still carrying an unconsumed handle.
- **Drain.** Closing admission and testing the live count must serialize
  with spawn. Wake all relevant wait sites on cancellation without
  holding the scope lock through a scheduler switch. Cancellation masking
  protects the drain itself. Never wait for children while holding a
  lock they need for completion.

At a [parent check](scheduler.md#interrupting-a-wait), carry the
target through the cancellation edges of ordinary calls. Clean up
intervening scopes inside out. Only the target scope consumes its
interruption and turns the published failure into an error return.
Keep pending targets live through the drain. An inner scope may have
its own failure or timer, so one wake must never clear an outer
target or a separate ancestor cancellation.

Give each timeout its own outcome slot and timer registration.
The timer needs only synchronized control state and a stable target.
Keep the body closure and its result on the caller's task. A winning
timer records a targeted interruption and wakes the current wait.
Retire the registration on exit and ignore stale wakes, including
when the task has entered another timeout. Preserve task identity
and restore the enclosing scope before the caller resumes.

Test both orders of completion, simultaneous failures, cancellation before
first dispatch, a failed second admission, conditional first reads, and
a parent's early return. The [scope exit rules](parallel.md) determine the
visible outcome in each case.
