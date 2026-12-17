# Summary

[What Finch is for](intro.md)

# Writing an application

- [One request, two tasks](request.md)
- [Calls, files, and visibility](calls.md)
- [The Finch prelude](prelude.md)
- [Values, optionals, and guard](values.md)
- [Construction, methods, and mutation](construction.md)
- [Everyday Finch](everyday.md)
- [Mutable closures](closures.md)
- [Who advances an iterator?](iteration.md)
- [Typed failures and optional chaining](errors.md)
- [Traits and packages](traits.md)
- [Wrapper structs, coherence, and erased receivers](conformance.md)
- [Deriving serializers and debug descriptions](reflection.md)
- [Writing an encoder library](encoding.md)
- [Writing a decoder by hand](decoding.md)
- [Parallel work and cancellation](parallel.md)
- [Cancellation-safe scoped operations](scoped.md)
- [Starting green threads and joining them](tasks.md)
- [Sharing and transfer](isolation.md)
- [Inferred sharing and cycle facts](markers.md)
- [Resource ownership with RAII](resources.md)
- [Weak references and optional checks](weak.md)
- [Concurrent work without manual channels](flows.md)
- [Merging streams](merge.md)
- [Locks, mailboxes, and resource leases](sync.md)
- [Shared application state](state.md)

# Design patterns

- [Design patterns in Finch](patterns.md)
- [Following a report request](pattern-review.md)
- [Creating objects](patterns-creation.md)
- [Composing types](patterns-structure.md)
- [Coordinating behavior](patterns-behavior.md)
- [Values, functions, and resources](patterns-values.md)
- [Application boundaries and persistence](patterns-application.md)
- [Concurrency and coordination](patterns-concurrency.md)
- [Reliable services and messaging](patterns-reliability.md)

# Compiler and code generation

- [The first native executable](compiler.md)
- [MIR, ownership, and cleanup paths](mir.md)
- [Lowering MIR to Cranelift](cranelift.md)

# Memory and task boundaries

- [Ownership and storage](memory.md)
- [Local RC, atomic RC, and copy-on-write](counts.md)
- [Finding and collecting local cycles](cycles.md)
- [What the compiler inserts before a send](handoff.md)

# Runtime and interop

- [Scheduling and I/O](scheduler.md)
- [Workers, stacks, and sysmon](workers.md)
- [The C ABI and foreign stack bridge](ffi.md)
- [Importing Rust crates](interop.md)

# Iterating on the design

- [Implementation plan](plan.md)
- [Design decisions and open questions](decisions.md)
- [How other languages handle these decisions](comparisons.md)

[Gemini decision record](gemini.md)
