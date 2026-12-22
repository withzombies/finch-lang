# RFC — Storing closures that several tasks can call

**Status** — Accepted and implemented in December 2026. The guide has the
rules in force: [storing a closure](../../../guide/src/functions-and-closures.md#storing-a-closure-that-several-tasks-call)
and [closures in trait methods](../../../guide/src/traits-and-generics.md#closures-passed-to-a-trait-method).
Below, *today* describes the compiler at `91738a1`, before the change. The
sections after the results are the proposal as it was reviewed.

## Results

The implementation differs from the proposal in four ways:

- **Trait methods need the mark.** The proposal left parameters alone. A
  call through a trait cannot see the implementation, so a closure passed
  there could run on two tasks unchecked and lose updates. A plain closure
  parameter of a trait method now stays on the calling task. `& Send` in
  the requirement lets implementations share it.
- **A function that shares its argument must say so to become a value.**
  Generic code could give such a function an unchecked closure from a class,
  a tuple or `self`. It is refused with `E0421` where a later call would be
  unchecked, unless its parameter is marked `& Send`.
- **A plain closure in an immutable `let` can convert** in the same
  function, because Finch still sees its captures there.
- **Reading a `var` is accepted.** The closure keeps the value from when it
  was written, as closures for parallel tasks already did. Writing to one
  is refused.

The unresolved questions have these answers:

1. An actor that stores a closure capturing itself is reclaimed. A class
   with a `Mutex` is not yet, with or without a closure.
2. A sendable closure may return a private value. Each call belongs to one
   task, which receives the result.
3. A type alias can name the type, as in
   `typealias Handler = ((Request) -> Response) & Send`.
4. The `RouteAction` exception is gone. `http.Router` stores ordinary
   sendable closures.
5. Porting `wisp` in a scratch copy let its routes be a plain array of
   structs. One closure middleware replaced a struct and its trait
   implementation, 22 lines instead of 30.

## Summary

Let a function type promise that its closure is safe to share:

```finch,ignore
struct Route {
    let path: String
    let handler: ((Request) -> Response) & Send
}
```

The compiler would check the promise where the closure is written. A
closure that changes a captured `var` could not be stored in `handler`.
A struct whose fields all keep such a promise would be `Send`, so a program
could put it in an array, return it from a function or give it to an actor.

Function types without `& Send` would keep today's meaning and limits.

## Motivation

A web framework keeps a table of routes. Each route pairs a path with a
closure, and every request task reads the table. The obvious design is an
array of structs like `Route`. The compiler rejected it.

The `wisp` framework in `finch-wisps` met this limit. It wraps
`http.RouterBuilder` to hold its handlers and makes each middleware a type
that implements a trait. The standard router avoids the limit through a
compiler exception that only `stdlib/http` can use.
Event handlers, job queues, retry policies and validators have the same
shape: a value holds some behavior, and many tasks use the value.

### Why the compiler refuses

Copying a struct copies its fields. For a closure, that field is a
reference to the variables it captured. Both copies change the same ones.

```finch
struct Counter { let next: () -> Int }

func main() {
    var hits = 0
    let counter = Counter(next: { () -> Int in
        hits += 1
        return hits
    })
    let copy = counter
    let first = counter.next
    let second = copy.next
    _ = first()
    precondition(second() == 2)
}
```

Within one task this is useful and predictable. Across tasks it would be
shared mutable state with no lock, and nothing in the type
`() -> Int` would warn the reader. **Refusing to share it is correct.**
The problem is that `() -> Int` describes a harmless closure too.

### What works today

The compiler already follows a closure from the place it is written. It
accepts a safe one as long as it can see that place.

| How the struct reaches another task | Closure captures only fixed values |
| --- | --- |
| Built and used in the same function | Accepted |
| Passed as an argument to a function that starts tasks | Accepted |
| Held in a field of another local struct | Accepted |
| Returned from a function | `E0421` |
| Read from an array | `E0423` |
| Stored in a class | `E0421` |
| Stored in an actor or sent to one | `E0418` |
| Passed where a generic type requires `Send` | `E0368` |
| Converted to `any Trait & Send` | `E0370` |

A closure that changes a captured `var` is rejected in every row.
For example, this program compiles:

```finch
struct Hook { let run: (Int) -> Int }

func call(_ hook: Hook) -> Int {
    let run = hook.run
    return run(1)
}

func main() {
    let hook = Hook(run: { n in n + 1 })
    par let first = call(hook)
    par let second = call(hook)
    precondition(first + second == 4)
}
```

Moving the construction into a helper hides the closure. The field's type
is all that remains, and it promises nothing:

```finch,compile_fail
struct Hook { let run: (Int) -> Int }

func call(_ hook: Hook) -> Int {
    let run = hook.run
    return run(1)
}

func adding(_ amount: Int) -> Hook { Hook(run: { n in n + amount }) }

func main() {
    let hook = adding(1)
    par let first = call(hook)
    par let second = call(hook)
    print(first + second)
}
```

**Reject** with `E0421`: *unrestricted function type admits mutable
captures*. Extracting a function should not normally change whether a
program compiles.

### What to write instead

Name the behavior with a trait. `any Trait & Send` already carries the
promise in the type and works in arrays, classes and actors.

```finch
trait Step { func run(_ n: Int) -> Int }

struct Adding { let amount: Int }
impl Step for Adding { func run(_ n: Int) -> Int { n + self.amount } }

struct Hook { let step: any Step & Send }

func adding(_ amount: Int) -> Hook { Hook(step: Adding(amount: amount)) }

func main() {
    let hook = adding(1)
    par let first = hook.step.run(1)
    par let second = hook.step.run(2)
    precondition(first + second == 5)
}
```

This is safe and complete. The cost is a named type for each behavior and
a field for each captured value.

## Guide-level explanation

A struct can keep a closure and call it later. If several tasks will use the
struct, say so in the field's type:

```finch,ignore
struct Hook { let run: ((Int) -> Int) & Send }

func adding(_ amount: Int) -> Hook { Hook(run: { n in n + amount }) }

func main() {
    let hook = adding(1)
    par let first = call(hook)
    par let second = call(hook)
    print(first + second)
}
```

`& Send` means *any number of tasks may call this at the same time*. The
closure may use fixed values, actors and atomics. It may not change a `var`
from outside, because two tasks could change it at once:

```finch,ignore
var hits = 0
let hook = Hook(run: { n in
    hits += n    // error: a sendable closure cannot capture `var hits`
    return hits
})
```

To count across tasks, capture an actor or an `Atomic` owner instead.

Leave `& Send` off when one task owns the struct. The closure may then
change what it captures. Function parameters never need it, since the
compiler works out what each function does with its closure.

## Reference-level explanation

### The type

`((Int) -> Int) & Send` is a function type whose closure any number of
tasks may call at the same time. The spelling follows `any Trait & Send`.
Parentheses around the function type are required. Without them,
`(Int) -> any Step & Send` could mean a sendable function or a function
that returns a sendable value.

### What the closure may capture

Check a closure where it is converted to the sendable type:

- It may capture a `let` whose type is `Send`, including an actor and an
  `Atomic` owner, and another sendable closure.
- It may not capture a `var`, a value local to one task, a `Scope` or a
  borrowed cursor.
- It may not `move` a capture out, since it can be called more than once.

These are today's rules for a closure that several tasks call. Report the
error at the capture, as `E0422` does now.

### Conversions

- A sendable function converts to the plain type with the same signature.
- A plain function value does not convert to the sendable type. Its
  captures are no longer known.
- A closure literal converts if its captures pass. So does a named
  function, which captures nothing.

### Parameters stay as they are

Finch infers whether a function shares its closure argument with other
tasks, so ordinary signatures need no annotation. Keep that. When a
function stores a closure parameter in a sendable field, infer that the
caller must supply a sendable closure. `RouterBuilder` works this way now.

Only stored fields, collection elements, return types and associated types
would need the new spelling. Those are the places where the type is the
only record left.

### Deriving `Send`

A sendable function type is `Send`. Structs, enums, classes and actors then
follow the existing field rules. `Hook` above becomes `Send` with no other
change, and every row in the table is accepted for it.

### Runtime

A closure shared across tasks needs an atomic reference count on its
captured environment and on everything the environment reaches. Converting
to the sendable type would promote them once. The runtime already does this
for closures it shares today.

That promotion had a bug until `ee7db68`: an environment holding another
closure kept a count that was not atomic, and HTTP servers crashed under
load. An implementation must extend the
[shared closure test](../../../crates/finchc/tests/shared_closures.rs) and run
the full memory checks in debug and release.

## Drawbacks

- The language gains a second kind of function type. Library authors must
  decide which one to store, and a wrong choice is hard to change later.
- Adding `& Send` to a public field is a breaking change for callers whose
  closures capture a `var`.
- Beginners may add `& Send` everywhere because an error mentioned it.
- `Send` would appear in more signatures. Finch has tried to infer it.

## Rationale and alternatives

**Store data instead of a closure.** A route table can hold a pattern and an
enum case, with one method that matches on the case. The table is `Send`
today, can be printed and compared, and an unhandled case does not compile.
Handlers then live apart from their paths, and each app defines its own
enum. This suits applications better than reusable frameworks.

**Change nothing.** The trait form works today and is explicit. This is the
current decision. Better diagnostics could suggest it when `E0421` names a
closure field.

**Infer the promise for each field.** The compiler could look at every
construction of `Hook` and mark the field sendable if all of them are safe.
Adding one unsafe closure in a distant file would then break unrelated
code, and a public type could not be checked without its callers.

**Copy captured variables when copying a struct.** Each copy would get its
own `hits`. This removes the hidden sharing but changes what closures mean
inside one task, where shared captures are a documented feature.

**Extend the router's exception.** Letting other modules name exempt types
would solve the framework case and leave a rule nobody can see in a type.

**Track closures through returns.** Summaries of function results could
accept the `adding` example. Arrays, actors, generic bounds and separately
compiled packages would still need a promise in the type. This could be
worth doing on its own.

**Use an attribute**, such as Swift's `@Sendable`. It means the same thing.
Finch already writes this idea as `& Send`, and one spelling is enough.

## Prior art

- **Swift** marks such a closure `@Sendable`. It checks captures where the
  closure is written and rejects a captured `var`. It is the closest match.
- **Rust** writes `Box<dyn Fn(i32) -> i32 + Send + Sync>`. The bound is part
  of the stored type, and the compiler checks the captures at the conversion.
  Axum and similar frameworks store their handlers this way.
- **Go** has no such rule. A stored function can change a shared variable,
  and the race detector finds it only if a test runs that path.
- **Kotlin** also allows it and leaves the locking to the programmer.

## Unresolved questions

1. Can a shared class or actor that stores a closure capturing itself form
   a cycle the runtime never reclaims? What would the compiler report?
2. Should a sendable closure be allowed to return a value that is not
   `Send`? Calling it is safe, but the result cannot leave the task.
3. Should a type alias be able to name a sendable function type, so that a
   library writes `Handler` once?
4. Can the `RouteAction` exception be deleted, with `http.Router` storing
   an ordinary sendable closure? If not, the design is missing something.
5. Is there enough demand beyond `wisp` to justify a second function type?

## Future possibilities

- `http.Router` and `wisp` could store handlers in the same way, with no
  compiler exception for the standard library.
- A closure that runs once and may move its captures could follow the same
  pattern with a different promise.
- The compiler could suggest `& Send` when `E0421` names a closure field
  declared in the same package.

## Checks before accepting

- Port `wisp` route storage and closure middleware on a branch. Compare the
  code with its trait version.
- Remove `checked_route_action` from the
  [closure checks](../../../crates/finch-sema/src/closures.rs) and pass the HTTP
  tests.
- Cover each row of the table with an accepted and a rejected program,
  including a closure that captures another closure.
- Confirm that existing programs compile unchanged.
- Update the guide's chapters on closures, sharing and traits together.
