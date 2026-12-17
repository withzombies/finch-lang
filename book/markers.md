# Inferred sharing and cycle facts

The compiler derives both facts. `Send` is available as a trait bound.
Acyclicity stays inside the compiler and runtime. Neither fact requires
a declaration on a type.

| Property | Meaning | Who uses it |
| --- | --- | --- |
| `Send` | Several tasks may keep using their own copies safely. | A generic function, an erased value, or a child capture |
| `sending T` | Transfer exclusive access to a region. | A caller handing off task-local state |
| Acyclic | No cycle is reachable through strong storage edges. | The compiler deciding whether to emit a collector barrier |

## Derive from the representation

```finch
struct Message {
    let body: String
}

class Scratch {
    var bytes: [Int]
}

func publish<T: Send>(_ value: T, to bus: Bus<T>) {
    bus.publish(value)
}

func process(_ buffer: sending Scratch) {
    buffer.bytes = buffer.bytes.appending(1)
}
```

Assume the bus has an infallible publish operation. The compiler derives
both facts for `Message`. It proves the storage of `Scratch` acyclic,
but class instances are task-local. Even a class with only `let` fields
cannot be shared. **Reject** passing a `Scratch` to `publish`. Accept a
transfer to `process` if the region can be disconnected and the sender
gives up access through every alias.

- Derive `Send` for scalar values, strings, and value aggregates whose
  fields and possible payloads are all shareable. Include private fields.
  An ordinary function type admits mutable captures, so a field of
  that type prevents deriving `Send`. A [particular stored closure](closures.md#sharing-a-stored-closure)
  can still cross tasks when the compiler proves its environment safe.
  Copies of a `var` binding can have independent
  values. Never share the mutable slot itself. A [closure](closures.md)
  retaining that slot stays task-local even when its contents are `Send`.
- A [file reference](resources.md) can be copied within a task. A struct
  containing it still fails `Send` because it reaches a task-local class.
- Derive `Array<T>: Send` when `T: Send`. A generic function that needs
  this fact must ask for it in its signature. An erased `any Renderable`
  loses it unless the type explicitly preserves `any Renderable & Send`.
- A class inside a struct, enum, closure, or erased value still
  prevents sharing. Trusted runtime handles such as `Mutex<T>` and
  [`Socket`](resources.md#sharing-a-socket) have checked rules.
  Socket copies retain one synchronized connection. Atomic reference
  counts alone cannot protect its I/O state.
  A [`Service<State>`](state.md#what-crosses-the-mailbox)
  handle shares a synchronized endpoint. Its type parameter identifies
  the state on the owner task. Copying the handle never copies a
  reference to that state. Safe code cannot declare `impl Send for T`.
- A [weak property](weak.md) can recover the original class. Include
  the link in isolation checks while excluding it from the strong
  ownership graph. A closure retaining a link object stays task-local.
- Compute [cycle facts](cycles.md) per concrete storage graph. For an
  unknown erased payload, assume a cycle is possible. **Reject** an
  `Acyclic` bound or manual implementation as a way to bypass a drain.
  A synchronized value can be shareable while still reaching a cycle.

## Across packages

Export the derived sharing conditions and internal cycle facts in the
compiler summary. If a public message gains a private class field, its
loss of `Send` can break downstream callers. Report the dependency path
from the failing capture to the field. Include a change in derived
shareability in public API comparisons. A change to cycle reachability
invalidates dependent code generation even when the layout stays fixed.

A [Rust wrapper](interop.md) must establish mobility, sharing, and
destruction independently. A Rust type's ability to change workers alone
cannot establish safe concurrent access.
