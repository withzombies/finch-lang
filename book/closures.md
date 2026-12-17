# Mutable closures

**Decision.** Write ordinary function types for every closure parameter.
A function may retain a callback. The compiler proves when it stays
within the call and separately checks whether it can run on another
task. No closure attributes or additional keywords are required.
A closure running on the same task can update a captured `var`.

## One spelling for different uses

```finch
func visit(_ values: [Int], _ work: (Int) -> Void) {
    for value in values {
        work(value)
    }
}

func keep(_ work: (Int) -> Void) -> (Int) -> Void {
    return work
}

func distribute(_ values: [Int], _ work: (Int) -> Void) {
    values.parEach(limit: 4) { value in
        work(value)
    }
}
```

All three accept `(Int) -> Void`. The body of each function determines
what its caller must provide.

| Operation | Can the callback outlive this call? | Where can it run? |
| --- | --- | --- |
| `visit` | No | On the caller's task, possibly many times. |
| `keep` | Yes, through the result | Returning a closure leaves its existing task restrictions intact. |
| `distribute` | No, the workers drain first | Several child tasks can invoke it concurrently. |
| `scope.spawn` | Yes, until its owning scope drains | A single child task. |
| [`tasks.withTimeout`](patterns-reliability.md#a-timeout-stays-on-the-calling-task) | No | On the caller's task, at most once. |
| [`tasks.withCancellation`](tasks.md#cancelling-one-operation) | No | On the caller's task, at most once. |

A stored callback can require an ARC environment even if it always
runs on the same task. A parallel loop can finish every invocation
before returning and still require safe concurrent captures. Parking
an ordinary call alone implies neither retention nor a new task.

## Two blocks can share one local

```finch
var attempts = 0
let page = scoped {
    attempts += 1
    return fetchPage(id)
} onExit: {
    metrics.addAttempts(attempts)
}
```

The [scoped operation](scoped.md) runs both closures on the calling
task. The exit action observes the latest count even if the fetch
parks and is cancelled. Assume a bounded local counter update. A local
declared inside the body is out of scope in its sibling block. Capture
shared state from outside, or use `acquire:` for a resource both need.
Reject transferring a value with `sending` in the body if the exit
action still needs it.

## Same task, same variable

```finch
func sum(_ values: [Int]) -> Int {
    var total = 0
    values.forEach { value in
        total += value
    }
    return total
}
```

For `[2, 3]` the result is 5. The sequential `forEach` calls the body in
order and finishes all invocations before returning. The closure updates
the same local the caller reads. A helper may park on that task without
starting another task. Keep the slot live across the suspension.

The checker can prove `forEach` finishes using its callback before
returning. If the implementation starts saving the callback, record
that it may escape and recheck the affected callers. A normal captured
counter can move into shared task-local storage. A captured connection
can now remain checked out longer. A captured child scope must still
stay within its supervisor.

Keep local mutable access exclusive during an update. Reject a second
overlapping access through a callback reentering a value being edited.
A sequence of completed reads and writes through two closures is fine.

## A counter that survives its creator

```finch
func makeCounter() -> () -> Int {
    var count = 0
    return {
        count += 1
        return count
    }
}

let next = makeCounter()
let alias = next
let first = next()
let second = alias()
let independent = makeCounter()
let fresh = independent()
```

Expect 1, 2, and 1. The two aliases share one captured variable. Each
factory call creates a fresh one. A `let` binding keeps the function
binding fixed. Its private state can still change.

When a closure escapes, move a captured mutable slot into a task-local
environment. Rewrite all same-task accesses to that slot, including
accesses in other closures. Do not silently snapshot it on return.
Capture a `let` by its ordinary field semantics. To freeze a value,
introduce a `let snapshot = count` before creating the closure.
For a [pending parallel result](parallel.md#capturing-a-pending-result),
delay the read until first use, scope escape or cross-task handoff.

A callback stored by an [observer](patterns-behavior.md#observer)
also escapes. A callback retaining its owning class can form a
[cycle](cycles.md).

When a missing target is acceptable, let the registration store a
[weak owner](weak.md#a-callback-can-outlive-its-target) and supply it
as an argument. Capturing `self` or a bound method retains the receiver.
An escaping same-task closure can retain a [file or lease](resources.md).
A [saved lookup](patterns-values.md#loan-pattern) keeps a connection
checked out through its last alias, including through a captured
struct. Reject sharing this task-local closure with parallel workers.

Escape analysis can remove an allocation when no alias survives the
frame. It must preserve the shared slot seen by both `next` and `alias`.
Moving a variable to the heap cannot extend a child task scope.

## Crossing a task boundary

```finch
var total = 0
values.parEach(limit: 4) { value in
    total += value
}
```

**Reject** the write to `total`. Point at the capture, the write, and the
operation that can run several copies concurrently. Bounded parallelism
and joining before return still allow overlapping accesses. The same
restriction applies to a child closure passed to `scope.spawn`.

For a parallel computation, return independent values and combine them
in the parent. Use a [synchronized handle](state.md) for updates that
must become visible immediately.

```finch
let scores = values.parMap(limit: 4) { value in score(value) }
let total = sum(scores)
```

Assume at most one million scores between −1,000,000 and 1,000,000
each, as in the [report](request.md). Every partial sum fits in
`Int` in any [completion order](flows.md#fan-in-and-a-bounded-pipeline).
With unrestricted scores, even a final sum that fits can be misleading.
Let M be the maximum `Int`. Adding M, 1, −1 traps on the second step.
Adding M, −1, 1 succeeds. [Checked addition](everyday.md#recovering-from-overflow)
can report the first overflow. Saturating each step gives M − 1 in
the first order and M in the second.

When a child closure directly reads a local `var`, take a shareable
snapshot at admission. A preexisting closure that already captures a
mutable slot cannot cross tasks. Copying its environment would silently
change the behavior of its aliases. **Reject** sending `next` above even
though its captured integer alone is shareable. An explicit exclusive
transfer of other values follows the [sending rules](isolation.md).

A [service call](state.md#what-crosses-the-mailbox) crosses tasks even
though only one owner invokes the closure. Record that the factory and
the operation can run on the owner and that the operation may outlive
a cancelled wait. Require shareable captures. The owner supplies the
state locally, so the state argument itself needs no `Send` bound.

## Checking a forwarding helper

```finch
var total = 0
visit(values) { value in total += value }
let add = keep { value in total += value }
add(1)
distribute(values) { value in total += value }
```

For `values = [2, 3]`, `total` is 6 after `add(1)`. **Reject** the
last call. Trace the write back to the captured variable and show
that `distribute` forwards `work` into `parEach`. The closure must be
safe to share even though its source type says only `(Int) -> Void`.

Check whether a particular closure can be shared from its captures.
A named generic type parameter still needs its ordinary bounds.
A parallel invocation cannot share a task-local class or a mutable
slot. A single child may receive an exclusive transfer only under
the existing [handoff rules](isolation.md). Never silently consume a
caller's aliases to make a callback compile.

## Sharing a stored closure

**Decision.** For direct task arguments and captures, check the
particular value crossing the boundary. For a [`T: Send` bound](markers.md#derive-from-the-representation),
require a guarantee that holds for every value of the type.

```finch
struct Job {
    let run: () -> Int
}

func execute(_ job: Job) -> Int {
    job.run()
}

func pair(_ job: Job) -> (Int, Int) {
    par let left = execute(job)
    par let right = execute(job)
    return (left, right)
}

let answer = 42
let fixed = Job(run: { answer })
let counter = Job(run: makeCounter())
let results = pair(fixed)
```

Expect `(42, 42)`. Both children can read the immutable integer.
`pair` requires its caller to supply a job safe to share. Infer this
requirement from the two child calls and forward it through helpers.
Calling `execute(counter)` twice on the current task still returns
1 and then 2.

**Reject** `pair(counter)`. Trace the child argument through `Job.run`
to the mutable `count` in [`makeCounter`](#a-counter-that-survives-its-creator).
Copying the job preserves the captured slot. A `let` field fixes which
closure runs, while the closure can still change its state.

```finch
func identity<T: Send>(_ value: T) -> T {
    value
}
```

Accept `identity(answer)`. **Reject** `identity(fixed)`. Here `T` is
`Job`, which also admits `counter`. The diagnostic should explain
that the unrestricted function field prevents deriving `Job: Send`.

For a direct capture of an array of jobs, check every possible
element. A snapshot containing only `fixed` is safe. Inserting
`counter` into a later copy disqualifies that copy. At a branch
merge, require proof on every incoming path. If an opaque call loses
the proof, keep the result usable locally and reject sharing it.

## Giving away a capture

**Decision.** Keep ordinary closure syntax. When a closure gives
away a captured object, prove it can do so at most once across all
aliases and forwarding calls. Use [`Scratch` and `process`](markers.md#derive-from-the-representation)
from the sharing example. The parameter of `process` is `sending Scratch`.

```finch
func once(_ work: () -> Void) {
    work()
}

func twice(_ work: () -> Void) {
    work()
    work()
}

let buffer = Scratch(bytes: [10])
once { process(buffer) }
```

The call appends 1 once and gives up the caller's access to `buffer`.
**Reject** replacing `once` with `twice`. Even on one task, the second
call would give away the same capture again. Point to the consuming
call and the helper's repeated invocation.

```finch
let other = Scratch(bytes: [20])
let run = { process(other) }
let again = run
run()
again()
```

**Reject** `again()`. Copying the closure creates another path to the
same capture. Also reject a later read through a saved alias of
`other`. In contrast, `twice { process(Scratch(bytes: [20])) }`
creates a fresh object on each invocation and is valid. A closure
that just reads a [shared socket](resources.md#sharing-a-socket)
can run repeatedly too.

For `scope.spawn`, the child entry runs zero or one times. An exclusive
handoff relinquishes the sender's aliases when the operation takes
the capture. A cancelled child that never starts still releases it.
Proving one invocation alone never authorizes sharing a mutable slot
or bypasses the [isolation checks](isolation.md).

## Compiler checks

**Implementation proposal.** Infer a summary for each closure
parameter while checking the callee. Follow aliases through fields,
returned values, nested captures and forwarded arguments. A branch
that stores a callback makes retention possible even if most calls
take another branch. Include cancellation paths and child drains.

1. Record whether the callback can survive this call, which results
   or storage retain it, and which task boundaries it can cross.
   Track how often it can run. Combine sequential uses across aliases
   and take the maximum across mutually exclusive branches. Check loop
   back edges, forwarding, recursion and possible reentry. Treat unknown
   use or unchecked retention as potentially repeated. Reject a consuming
   capture when a second invocation cannot be ruled out. Keep ordinary
   reusable callbacks legal. Iterate recursive groups until stable.
2. Export these facts in the [module summary](compiler.md#separate-compilation-and-incremental-builds).
   Check callers against the summary without loading the callee body.
   Show inferred behavior in API documentation and editor hovers.
   A change from sequential to parallel use can break callers even
   with the same source signature. Recheck dependents when facts change.
3. Preserve the facts through higher-order calls. At an indirect call
   cover every possible target. For an open trait require an interface
   guarantee that every implementation satisfies, or use a conservative
   bound. A newly loaded implementation cannot invalidate checked code.
   Require a checked [foreign callback contract](ffi.md#blocking-calls-and-callbacks)
   before trusting code the compiler cannot inspect.
4. If lifetime is unknown, assume the closure may escape. Use owned
   captures when legal. Reject an escaping child scope. If task use
   is unknown, require shareable captures or reject the call. Never
   infer safety from missing facts.

Safety checks run in every build. Only after they succeed may the
compiler choose a stack slot, inline the body or remove ARC operations.
Keep captures stable while parked and follow the [stack rules](workers.md).
Compare optimized and unoptimized runs for identical alias behavior.
A proven nonescaping callback can still return one of its arguments.
A [returned resource](pattern-review.md#2-what-may-leave-a-scoped-operation)
follows ordinary ARC.
