# Parallel work and cancellation

A regular call runs in the current task. It may wait for a socket or
another task without changing its signature. A function such as `map`
can call either kind of helper. Neither starts parallel work implicitly.

## Fixed work uses par let

```finch
par let left = fetch(for: a)?
par let right = fetch(for: b)?
return .ok(combine(left, right))
```

1. Evaluate the arguments of each direct call in the parent, once, from
   left to right. Check their [isolation](isolation.md). Schedule a child
   when its declaration runs.
2. Join a child on the first read of its binding. Reuse that local result
   on subsequent reads. Reading a binding to compute another child's
   arguments can therefore serialize the calls.
3. Keep the task in the enclosing block until it has finished cleanup.
   The result is a value. No task handle escapes.
4. Use [withScope](tasks.md) when the number or lifetime of children
   depends on the input. Both forms use the same runtime scope.

## Scope exit and failure

A child declared with [postfix `?`](errors.md#propagation-in-parallel-work)
signals failure as soon as its call returns `.err`. The scope immediately
requests cancellation of all unfinished siblings and wakes the parent.
First read controls when the parent waits for a value. It never gates
failure notification. Without `?`, a returned `.err` is ordinary data.

| Situation | Proposed outcome after all children finish |
| --- | --- |
| Normal exit | Cancel unused work, join it, and return the computed value. |
| Child signals failure | Cancel siblings, wake the parent, and propagate the first signalled error. |
| Independent failures race | Serialize publication, preserve secondary errors for diagnostics. |
| Ancestor cancellation | Propagate cancellation even if a child also signalled failure. |

A plain `.err` used as a return value takes the normal exit path unless
explicitly propagated. Earlier side effects stay visible. Evaluate a
return expression before teardown and drop its value if a different
outcome wins. To require a side effect to complete, read its binding
before leaving. Treat unused result bindings as diagnostics.

After closing admission, signal cancellation to unfinished children
and wait for all of them. Run each armed action at its operation
boundary. Release the remaining local references in reverse order.
Surviving aliases keep their resources alive. Process
[nested operations](scoped.md) inside out. The runtime masks
cancellation during mandatory cleanup. Never wait on work that
needs a lock held by the draining task.

## Why the wait order matters

Suppose the left child is parked on a socket and the right child signals
failure. The parent may already be joining the left child. Publishing the
failure wakes the parent and requests cancellation of the left child.
The socket wait wakes, the task releases its resources, and the scope can
finish with the original error. This is the test for failure timing.

Cancellation is cooperative. Check at task entry, before parking, on
resumption, and at loop polls. Deadlines belong to a task subtree. Even
a function returning `Void` needs a cancellation path. Native calls that
never return require [worker recovery](workers.md). Their scope cannot
pretend cleanup has completed.
