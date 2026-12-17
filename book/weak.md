# Weak references and optional checks

**Decision.** Allow `weak var` on stored class properties whose type is
an optional class reference. Reading the property produces an ordinary
optional. Use the existing [optional checks](values.md#keep-the-name-after-unwrapping).
Keep closure captures strong by default. The initial design has no
weak capture lists.

## A child can outlive its parent

```finch
class Node {
    let name: String
    var children: [Node]
    weak var parent: Node?
}

func attach(_ child: Node, to parent: Node) {
    parent.children = parent.children.appending(child)
    child.parent = .some(parent)
}

func parentName(_ child: Node) -> String {
    child.parent?.name ?? "No parent"
}
```

The parent keeps its children alive. A child can find its parent without
keeping it alive. With a parent named Root, the lookup returns Root.
Keep the child and release the final strong reference to the parent.
The same lookup now returns No parent. A weak back edge breaks this
cycle. It cannot prevent an accidental cycle through the children array.

## Check once and keep the result

```finch
func show(_ node: Node) {
    print(node.name)
}

func showParent(of child: Node) {
    guard let parent = child.parent else { return }
    show(parent)
}
```

Read the field once. If the target is alive, acquire a strong reference
as part of that read. Otherwise return `nil`. A successful guard binds
a normal `Node`. If `show` parks, its argument stays alive. Reassigning
the weak field later cannot change the object already bound to `parent`.

| Expression | What it keeps alive |
| --- | --- |
| `child.parent?.refresh()` | A live parent through the call. Skip the call on absence. |
| `if let parent = child.parent { show(parent) }` | A live parent for the binding's lifetime. |
| `let saved = child.parent` | An ordinary strong `Node?` snapshot. Saving it can extend the parent's lifetime. |
| `child.parent!` | A successful read yields a strong reference. Absence traps. |

A separate presence test cannot make a later read nonoptional. Each
read observes the current slot. **Reject** `show(child.parent)` because
`show` expects a `Node`. Suggest binding it once. No separate `isAlive`
test, manual upgrade method, or unchecked reference kind is needed.

## A callback can outlive its target

When the library controls registration, let it store the weak property.
The [Observer example](patterns-behavior.md#observer) uses this call
inside a view method.

```finch
let subscription = model.observe(owner: self) { view, event in
    view.render(event)
}
```

The library checks its weak field before invoking the callback. The
closure receives a live `View` as its first argument. Passing `self` to
the registration call does not capture it. Using `self.render(event)`
inside the closure would retain it. Passing a bound method such as
`self.render(_:)` also retains its receiver.

## What we lose without weak captures

Consider a third-party timer that only accepts `() -> Void`. There is
no owner parameter. We can still let the view disappear while the timer
keeps its callback by putting a weak property on a small helper.

```finch
class ViewLink {
    weak var target: View?
}

impl View {
    func scheduleRefresh(on timer: Timer) {
        let link = ViewLink(target: .some(self))
        timer.onTick {
            guard let view = link.target else { return }
            view.refresh()
        }
    }
}
```

The timer retains the closure, which retains the link. Only the final
edge to the view is weak. Read the property **inside** the callback.
Saving `let view = link.target` outside and capturing that optional
would keep a live view strongly referenced. Each tick checks anew.

**Accepted tradeoff.** A callback-only API can cost a helper declaration
and another allocation. Two independently optional targets need separate
weak properties. Most dependencies should be written in Finch, so library
authors can offer [pull iteration](flows.md#a-sequence-that-can-stop-early)
or put the weak owner in the registration. A wrapper can keep the helper
private when adapting a callback-only API.

If delivery may park, choose when the strong reference starts. The
owner-aware API holds the target through the callback. A link allows
checking after a long wait so the target can disappear during the wait.
Neither approach cancels a timer or removes an idle subscription.
Use a scoped operation for prompt shutdown. Keep strong captures for
required work such as finishing a file write.

## Keep weakness out of function types

Assigning a present value stores only a weak link. Assigning `nil`
clears it. A synthesized constructor takes `Node?` for the example
field. Pass `parent: nil` for a root unless the declaration supplies
`= nil`. Storing a parent never weakens the caller's own reference.

**Reject** `weak var count: Int?`, `weak var parent: Node`, and
`func show(_ node: weak Node)`. A function accepting or returning a
possibly absent node uses `Node?`. Reject `weak` on locals, computed
properties, and closure captures. A library that needs a list of weak
observers can store registration objects with weak fields. No public
`Weak<T>` wrapper is required.

## What the compiler and runtime must prove

- **Lifetime.** Try a control block created on the first weak store.
  It survives while weak links exist. A read must either retain a live
  target or observe absence in one indivisible operation with respect
  to destruction. Never load a raw address and retain it later. An
  expired link must stay expired when object storage is reused.
- **Destruction.** Mark the target unavailable before any cleanup hook
  runs. During [cycle collection](cycles.md), invalidate links to the
  entire dead set before destroying any member. Ignore weak edges when
  computing strong reachability. Uncollected strong cycles can delay
  the point at which a weak read observes absence.
- **Isolation.** A weak link can recover access to a mutable class.
  Count it during isolation analysis even though it contributes no
  strong ownership. A closure capturing a `ViewLink` still fails
  `Send`. Reject an exclusive [handoff](handoff.md) when
  the sender could recover the target through a retained weak link or
  the transferred graph could reach task-local state left behind.
  For the first experiment reject ambiguous crossings conservatively.

**Tests.** Retain a child after its parent dies. Repeat with a saved
strong snapshot and a parked call. Reassign the weak field and verify
the saved snapshot still points to the original parent. Deliver events
before and after view destruction, then cancel the registration. Try to
transfer a parent while retaining a child with an incoming weak link.
Ensure that recycled storage never makes an expired link readable.
