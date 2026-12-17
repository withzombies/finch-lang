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
separate handle API.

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
shutdown. The helper `serveOne(_ socket: sending Socket)` owns one
connection. It handles per-request failures locally. The scope itself
cannot be returned, stored, or captured by a child.

Here each accepted socket transfers once into a child. This spelling
requires checked transferring captures. The early shareable-only subset
cannot compile it. Bound simultaneous requests with a permit acquired
before accepting or spawning, released on child cleanup and failed
admission. Start the flusher in the service scope, never inside the loop.
If the loop ends, the scope cancels and joins outstanding work. A graceful
shutdown variant should stop admission and explicitly wait for requests
up to a deadline before cancelling stragglers.

With [`tasks.withTimeout`](patterns-reliability.md#timeout), the body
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

## Runtime records and lowering

```text
Scope  = parent, admission, children, live_count, first_error,
         cancelled, deadline, waiters
Child  = scope_ref, entry_thunk, captures, outcome, join_waiter
Task   = context, stack, current_scope, wait_registration, collector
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
    close admission and record any parent error
    rt_scope_cancel(group)      // unfinished children only
    rt_scope_drain(group)       // wait for live_count == 0
    resolve outcome and release unused slots
    run exit actions, release remaining locals, propagate outcome
```

- **Start.** Evaluate arguments once. Allocate a private task box and
  prepare captures using the [handoff rules](handoff.md). Under the scope
  lock either reject admission and clean up the box, or register the
  child and increment the count before enqueue. A rejected second spawn
  still drains the first. A cancelled child that never entered user code
  still owns its captures.
- **Run.** A generated thunk takes the captures and invokes the ordinary
  function. On a propagated failure, record the failing child's identity
  under the scope lock, close admission, and mark unfinished siblings
  for cancellation immediately. Release the lock and wake the parent
  and affected waiters. Never wait for a join to trigger this step.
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

Test both orders of completion, simultaneous failures, cancellation before
first dispatch, a failed second admission, conditional first reads, and
a parent's early return. The [scope exit rules](parallel.md) determine the
visible outcome in each case.
