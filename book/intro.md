![Designing Finch](images/designing-finch.svg)

# What Finch is for

> **Deprecated Historical Archive:** *Designing Finch* (`book/`) is deprecated and preserved as an archived language-design and compiler-planning record (including the historical `book/gemini.md` decision record and `archive/gemini.txt` transcript).
>
> **Looking to learn or write Finch?** Read **The Finch Programming Language** in `guide/src/intro.md` (built from the repository root with `mdbook serve --open` or `mdbook build`), and consult **The Finch Standard Library** API reference in `stdlib-book/src/intro.md` (`mdbook serve stdlib-book --open`).

Finch is a proposed language for native applications. This book describes
how the language should work, from [one request handler](request.md) down
to [the machine code](cranelift.md). On **macOS arm64**, the initial
compiler (`finchc`), M:N green-thread and ARC runtime (`finch-rt`),
standard library (`stdlib/`), Rust import bridge (`finch-bindgen`), and
native examples are now implemented and verified by automated tests;
Linux arm64 and Linux x86-64 ports, movable stacks, and comparative
benchmarks remain open (see [the implementation plan](plan.md)).

Imagine a service that looks up a previous score and adds up new samples.
Today the lookup reads an in-memory table. Tomorrow it might wait for a
remote database. In Finch, callers still make the same ordinary function
call. If the lookup can now fail, its return type tells them so. The runtime
decides which worker runs the lookup and what else can run while it waits.

Finch aims to make that service as straightforward to deploy as a Go program
and as pleasant to model as a Swift program. We want a single native
executable, quick edits and rebuilds, and a small set of rules a developer can
use to reason about a request from start to finish.

## Make ordering explicit

Favor the fastest implementation that preserves the operation's
guarantees. Let green threads make progress independently. Deliver
[ready work](flows.md#deliver-ready-results-first) without waiting for
input positions. Give [dictionaries and sets](everyday.md#unordered-enumeration)
freedom to use their natural storage order. Preserve order where it
defines the data, as in arrays, or where the caller requests it.
Measure throughput, latency and memory before choosing a scheduling
strategy. Extra concurrency can also increase contention.

## What does a copy give you?

Use a [struct for a value and a class for a reference](values.md).
Copying a struct copies each field according to its type. If the struct
holds a label and an open file, the copies can have different labels
while both refer to [one file with one read position](resources.md#structs-and-collections).
Ordinary assignment leaves the original usable. Resources need no
move-only types or `Copyable` bounds.

The same model works for [actors](state.md#one-owner-several-methods).
One task owns a cache, an ordinary class instance. Clients copy a struct
holding a `Service<ProfileCache>` handle and send requests to that task.
Each lookup can return a profile struct. Removing the entry later leaves
that snapshot intact. The standard library supplies the mailbox and the
owner processes one call at a time. Finch needs no separate actor declaration.

The compiler still checks [what can cross a task boundary](isolation.md).
Clients can share the handle. They cannot share the cache instance.
An explicit `sending` transfer of a task-local object requires exclusive
access and makes every alias on the sending side unusable.

## Commitments

- **Ordinary calls can wait.** Many lightweight, stackful tasks run on a pool
  of OS threads (M:N). There is one function type for code that may or may
  not suspend. Overlap is explicit and children have a lexical lifetime.
- **Model the choices.** Use value types, traits, enums with payloads,
  exhaustive matching, and explicit handling of absence and failure.
- **Safe code must be memory safe and data-race free.** Tasks observe
  [sequentially consistent memory operations](parallel.md#what-other-tasks-can-observe).
  Use automatic
  reference counting (ARC) for lifetime and static isolation for access.
  Application authors should not have to annotate lifetimes.
- **Compile to the machine.** Start with Cranelift and a Rust runtime. Give
  applications ordinary imports for whole or selected Rust APIs.

These choices leave room for deadlocks, logical races, memory leaks from
cycles, and long stretches of CPU work. Each needs its own test or remedy.
Running without a runtime, importing any Rust crate unchanged, and matching
all of Swift's type system are outside the initial scope.

## How to read this draft

The [decision list](decisions.md) separates agreed direction from open
questions. [Comparisons](comparisons.md) show how other languages
handle similar cases. Fallible signatures use [typed results](errors.md) with both
type arguments explicit. Examples marked **Reject** describe
diagnostics we want. **Experiments** identify choices that need evidence.

Start with [a request handler](request.md) to judge the programming model,
or [the first executable](compiler.md) to see the smallest compiler we could
build. The [plan](plan.md) connects the two. To change a rule, update the
example that motivates it, the counterexample it must handle, and the test
that will settle the question.

This draft draws on the original Finch handoff and the
[Gemini decision record](gemini.md).
The handoff explored several implementations. The book keeps their rationale
and makes the assumptions we need to check explicit.

## Technical reading paths

The implementation plan orders prototypes. The technical chapters describe
the full design under consideration, including alternatives the first
prototype will omit. Exchange numbers refer to the local transcript in
`archive/gemini.txt`. Where an earlier sketch leaves a failure path open,
the chapters propose a rule to test.

- **Follow a mutable message.** Start with [region isolation](isolation.md),
  then [count modes](counts.md), [trial deletion](cycles.md), and the
  [exact instructions before a send](handoff.md).
- **Follow a task.** Start at [a spawn site](tasks.md), inspect
  [cleanup in MIR](mir.md), then follow [parking](scheduler.md),
  [worker handoff](workers.md), and the [foreign call](ffi.md).
- **Follow a type.** Give a [wrapper a conformance](conformance.md),
  inspect its ownership hooks, and follow [native lowering](cranelift.md)
  or the [Rust wrapper](interop.md).
