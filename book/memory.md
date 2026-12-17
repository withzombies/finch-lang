# Ownership and storage

Two arrays can share bytes without sharing the right to change those bytes.
Two tasks can hold a live reference to an object without having permission
to mutate it. Keep storage lifetime, value semantics, and isolation
separate in both the type checker and runtime.

## The first ownership convention

Give each initialized owned slot one claim on its heap references. A new
allocation starts with one claim. Start with owned arguments and results
and explicit operations in MIR.

| Operation | Ownership effect |
| --- | --- |
| Copy | Retain every owned reference in the copied value. |
| MIR move | Transfer a claim between compiler slots and clear the source slot. |
| Replace | Acquire and install the complete new value before releasing the old one, including on self-assignment. |
| Return | Move the result out before local cleanup. |
| Scope exit | Release each still-initialized owner once on that path. |

For a tagged enum, visit only the active payload. If constructing a value
fails partway through, release exactly the initialized fields. A descriptor
supplies destruction for objects of a particular layout. Count overflow
must fail before wrapping. A zero count cannot be resurrected. Add
[weak properties](weak.md) after ordinary retain and release work.
Initialize a weak slot without retaining the target. A successful read
acquires a strong claim. Clear the slot on assignment to `nil` and
release its control block claim when the slot dies or is replaced.
For a fully initialized class with [`Drop`](resources.md#user-defined-cleanup),
invalidate weak reads before the hook and release fields afterwards.
Preserve observable cleanup order when optimizing away retains and
releases. For example, a saved alias must keep a subscription active
until the alias is cleared even if no later expression reads it.

An internal move can avoid copying a dead temporary. Assignment in Finch
keeps the original binding usable. [Resource handles](resources.md)
follow the same ARC rules as other classes. A scoped operation such as
`withLock` has a separate [`onExit` obligation](scoped.md) to unlock.

## What cleanup sees during assignment

**Decision.** Evaluate the replacement once and secure its references.
Set aside the displaced claims, install the entire replacement and end
the write access. Only then release the displaced claims. Apply this
order to locals, stored properties, optionals, array elements and
dictionary entries. A whole struct assignment is one replacement.

Here the screen owns a token. The token can look back at the live
screen through a [weak property](weak.md).

```finch
struct ScreenState {
    let version: Int
    let token: Token?
}

class Screen {
    var state: ScreenState
    var observed: Int
}

class Token {
    weak var screen: Screen?
}

impl Drop for Token {
    func drop() {
        guard let screen = self.screen else { return }
        screen.observed = screen.state.version
    }
}

let screen = Screen(state: ScreenState(version: 0, token: nil), observed: 0)
screen.state = ScreenState(version: 1, token: .some(Token(screen: .some(screen))))
screen.state = ScreenState(version: 2, token: nil)
print(screen.observed)
```

Expect 2. The second assignment releases the last strong reference
to the token. Its hook sees version 2 and an empty token field.
Weak references to the dying token already yield `nil`. The screen
itself is still alive. If another owner keeps the token, its hook
runs at final release and sees the state then current.

**Reject** `screen.state.version = 2` because `version` is a `let`
field. Replacing the whole state through the writable `state` property
is legal. This order governs what cleanup can observe within a task.
It supplies no synchronization between tasks.

## A copy-on-write trace

```finch
let a = [1, 2]
var b = a
b = b.appending(3)
```

1. Buffer A starts with one owner. Copying into `b` makes two.
2. The append allocates B, copies the two initialized elements, and appends
   3. Replacing `b` drops its claim on A. Each buffer now has one owner.
3. Leaving the block releases B and A. Each allocation is freed once.

First implement always-copy mutation as a reference for tests. Then allow
in-place mutation only under proven exclusive access, with enough capacity
and no outstanding foreign borrow. In the optimized runtime, apply
[lazy demotion](counts.md#check-on-demand) to eligible shared buffers
at that point. An ambiguous case takes the copy path.
Retain reference elements when copying. When moving a unique allocation,
destroy moved elements only at the destination.

Use length-delimited UTF-8 for strings. Track byte length separately
from the [grapheme count](everyday.md#what-is-one-character) so
`text.utf8.count` takes constant time. For arrays, check capacity
arithmetic, element alignment, and the initialized prefix. A trailing
zero cannot make embedded zero bytes safe for every C string API.

## Before introducing workers

Plain counts suffice while there is only one task. Switch to a uniform,
checked atomic implementation before publishing objects to multiple
workers. Start with conservative ordering and synchronized publication.
This buys time to measure the cost of biased counts against a correct
baseline. An atomic count protects lifetime only, as illustrated by
[Rust's Arc documentation](https://doc.rust-lang.org/std/sync/struct.Arc.html).

Even with atomic counts, prevent two tasks from accessing a mutable
payload without isolation. A task changing workers must observe its prior
writes. If local counts or candidate buffers arrive later, their ownership
must follow the task across migration.

## Cycles and latency

Strong cycles can leak. Keep the first memory milestone acyclic. Before
general reference graphs ship, choose a supported cycle policy.
Test explicit disconnection and local trial deletion. A collector experiment
must handle an unreachable ring, a ring kept alive by an external root,
a candidate destroyed before scanning, and a graph handed to a new task.
Shared cycles need a separate policy.

Measure maximum release depth and tail latency for a long list dropped
on a small stack. A recursive destructor chain can overflow even where the
source program uses no recursion. Experiment with a bounded worklist.
A worklist can limit stack use while still visiting every element.
Ordinary ARC destruction can scale with the graph released, including
at scope exit. Inside [an exit action or hook](scoped.md#when-an-assignment-releases-a-collection),
include the whole release triggered by the action in its work bound.
No pause-time guarantee follows from choosing ARC.

## Concrete buffer layout experiment

A value slot holds one handle. Null means empty. A nonempty buffer uses
the [object header](counts.md), then byte or element length, capacity,
alignment padding, and initialized storage. Compute the allocation size
with checked multiplication and addition, including any trailing string
terminator. Never build a Rust slice directly from a null empty handle.

| Specialization | Release and promotion work |
| --- | --- |
| `Array<Int>` | Release storage. Elements have no heap claims. |
| `Array<String>` | Release each initialized buffer and promote each local child when shared. |
| `Array<Node>` | Dispatch each release by cycle policy and enumerate strong edges for the collector. |

For `appending`, evaluate and own the incoming element before altering the
array. If it aliases an element in the old storage, a resize must preserve
that claim. Reuse a unique buffer with capacity. Otherwise allocate and
move the initialized prefix when unique or copy with retains when shared.
Commit the new length after initialization. When moving, retire the old
prefix without releasing moved elements again. Keep a separate experiment
for a two-word small string with inline bytes. Test the transition from
inline to heap at the byte boundary, including multibyte UTF-8 and a
foreign call that needs stable storage.

See [local collection](cycles.md) for descriptor generation and
[publication](handoff.md) for buffers crossing a task boundary.
