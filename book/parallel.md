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

### Capturing a pending result

Creating a local closure on the parent task does not read a `par let`.
The first executed read joins the child, even inside the closure.

```finch
par let user = fetchUser()
let show = { print(user.name) }
doOtherWork()
show()
show()
```

Assume `fetchUser()` returns a user named Ada. Even if the fetch is
still pending, the parent can run `doOtherWork()`. The first `show()`
waits if needed. Both calls print Ada using the same result. If neither
the closure nor the parent reads the binding, normal scope exit cancels
and drains any unused work. A child declared with `?` still signals
failure immediately.

Resolve pending captures before the closure can outlive the binding's
scope or cross to another task. For example, this function waits for
the user before returning the closure.

```finch
func makeGreeting() -> () -> String {
    par let user = fetchUser()
    return { user.name }
}
```

Apply the rule at the return leaving the scope, the store into
longer-lived storage or the handoff to another task. For a call, use
the [checked callback summary](closures.md#compiler-checks). Resolve
before passing the argument if the callee might retain it beyond
the scope or forward it to another task. A verified local synchronous
use can still wait at the read. Apply the same rule through aliases
and nested captures. Inlining cannot change when a wait occurs.

**Reject** a read of a still-pending binding in `onExit`, even through
a local closure. The join could park during mandatory cleanup. Read
the result before arming cleanup if the action needs it.

## What other tasks can observe

**Decision.** Safe Finch programs have *sequential consistency*.
Every observable execution must be explainable by one interleaving
of the tasks' memory operations that preserves each task's program
order. Each public atomic operation takes one position in that order,
even across different counters. An atomic read sees the latest write
to that counter preceding the read in that order.

```finch
func markAndRead(_ mine: Atomic<Int>, _ other: Atomic<Int>) -> Int {
    _ = mine.add(1)
    return other.read()
}

func race() -> (Int, Int) {
    let x = Atomic(0)
    let y = Atomic(0)
    par let a = markAndRead(x, y)
    par let b = markAndRead(y, x)
    return (a, b)
}
```

Expect `(0, 1)`, `(1, 0)` or `(1, 1)`. Both reads cannot return
zero. Whichever increment comes first precedes the other task's
increment and therefore also precedes that task's read.

**Reject** `mine.add(1, ordering: .relaxed)`. Finch exposes no
ordering parameter. A sequence of calls can still interleave with
other work. Use [one mutex operation](sync.md#the-mutex-owns-its-data)
when several fields must change together.

### When one action happens before another

Program order and the following guarantees constrain the interleaving.
They compose across tasks. If A happens before B and B happens before
C, then A happens before C. Later writes can still replace earlier ones.

| Earlier action | Later action |
| --- | --- |
| Prepare captures and publish a child through `par let` or `spawn` | The child starts executing. |
| Finish child cleanup and publish its terminal outcome | A join observes that outcome or the enclosing drain completes, even for discarded results. |
| Install protected updates and release a mutex | The next owner acquires it, including by direct grant. |
| Release a semaphore permit | An acquisition takes the corresponding permit. Independent permits need no ordering between them. |
| Commit a service request or reply | The owner adopts that request or the caller receives that reply. |
| Prepare and publish an [exclusive transfer](handoff.md) | The new owner adopts the complete graph, even when it will discard it. |
| Save a task and relinquish execution ownership | The task resumes on the same or another eligible worker. |

A [failure signal](#scope-exit-and-failure) can interrupt the parent
before the child finishes. A wake alone gives no access to the private
error payload. Cancellation requests can also precede cleanup. Wait for
the scope to drain before relying on its children's final effects.
Failed admission creates no delivery. Cancelling a service wait after
[dispatch](sync.md#one-reply-slot-per-service-call) gives no guarantee
that the owner has finished.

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
| Parent and child propagate failures, or several children fail | Keep the first failure recorded by the scope. Preserve secondary errors for diagnostics. |
| Ancestor cancellation | Propagate cancellation even if the scope has already recorded a failure. |

Suppose both checks return results with error type `CheckoutError`.

```finch
func checkout() -> Result<Order, CheckoutError> {
    par let inventory = checkInventory()?
    let payment = validatePayment()?
    return .ok(createOrder(inventory, payment))
}
```

If the parent records `.invalidCard` first, expect `.err(.invalidCard)`.
If the child signals `.outOfStock` first, expect `.err(.outOfStock)`,
even if its error payload becomes available last. The scope orders
the signals under one lock. Neither source order nor cleanup timing
breaks a tie. The winning error can differ across runs.

**Reject** the parent’s `?` if `validatePayment()` instead returns
`Result<Payment, PaymentError>`. Map the error to `CheckoutError`
before propagation, just as for a child.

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

## What if the parent is waiting elsewhere?

Assume `lookup()` returns `Result<Int, LookupError>` and
`waitForByte(_:)` calls a helper that waits for socket input.

```finch
func answer(_ socket: Socket) -> Result<Int, LookupError> {
    par let value = lookup()?
    waitForByte(socket)
    return .ok(value)
}
```

If the lookup fails while the socket is idle, `answer` must be able
to return the lookup error without receiving a byte. Interrupt the
parent at its next cancellation check, including a wait inside an
ordinary helper. Run cleanup through the intervening calls, drain
the failing scope and propagate the original error. The helper can
return `Void`. It never has to manufacture or handle a `LookupError`.
The caller of `answer` receives a normal `Result` and can keep working.

Remove the `?` and change the last line to `return value`. Now the
error is data. The parent keeps waiting for the byte before returning
that result. **Reject** keeping the `?` but changing the function's
error type to an unrelated `SocketError`. The lookup failure has no
implicit conversion to that type.

Interruption is cooperative. Check at task entry, before parking, on
resumption, at joins and at loop polls. A failure cannot interrupt
mandatory cleanup or undo a completed side effect. A genuine ancestor
cancellation still wins. Deadlines belong to a task subtree. Even
a function returning `Void` needs a cancellation path. Native calls that
never return require [worker recovery](workers.md). Their scope cannot
pretend cleanup has completed.
