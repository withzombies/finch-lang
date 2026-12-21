# How Finch compiles ownership and failure across tasks

A Finch function can return `.err(.soldOut)` with a native status of
`Ok`. It can also require its caller to transfer an argument even though
its signature says only `Flight`. Both happen in this program.

```finch
class Flight { var remaining: Int }
enum BookingError { case soldOut }

func reserve(_ flight: Flight) -> Result<Int, BookingError> {
    if flight.remaining == 0 { return .err(.soldOut) }
    flight.remaining -= 1
    return .ok(flight.remaining)
}

func gate() -> Int { 7 }

func book(_ flight: Flight) -> Result<(Int, Int), BookingError> {
    par let number = gate()
    par let left = reserve(move flight)?
    return .ok((number, left))
}

func main() {
    for seats in [3, 0] {
        let flight = Flight(remaining: seats)
        match book(move flight) {
            case let .ok((number, left)) => print(f"Gate {number}, {left} left")
            case .err(.soldOut) => print("Sold out")
        }
    }
}
```

The loop prints `Gate 7, 2 left` and `Sold out`. Each iteration creates a
fresh `Flight`. The gate lookup gives the reservation a sibling task.

Focus on `par let left = reserve(move flight)?`. The ownership requirement
travels **out to the caller** of `book`. The propagation test runs **inside
the child**. The parent may suspend while reading `left`. Its function
type carries no suspension marker.

## Which facts survive type checking?

Finch uses nominal types, local type inference and explicit function
signatures. A call resolves by name and ordered argument labels. Two
declarations that differ only in argument types would collide.
[Generic functions](traits-and-generics.md) specialize at concrete types.
An `any Trait` existential retains a witness table for dynamic dispatch.

The typed high-level intermediate representation (HIR) also carries
facts that have no spelling in the function signature. In this example
the crucial one is which argument the caller has to give up.

The [parser](https://github.com/withzombies/finch-lang/blob/main/crates/finch-syntax/src/parser/stmt.rs)
recognizes an outermost postfix `?` on a `par let` initializer. It stores
the operand, a propagation flag and the span of the question mark on the
statement. For `book`, type inference constrains the operand to
`Result<T, BookingError>`, using the enclosing function’s error type.
Unifying with the return type of `reserve` gives `T = Int`. Without `?`,
`left` would hold the entire `Result`, including any error.

`Flight` fails the structural [`Send` check](isolation-and-sending.md#value-sharing-with-send)
because its field is mutable. Transferring its identity requires exclusive
access. The [ownership analysis](https://github.com/withzombies/finch-lang/blob/main/crates/finch-sema/src/ownership.rs)
associates each binding with a set of possible origins, including
parameters, allocation sites and captured cells. At a control-flow merge
it unions possible origins and preserves moves from either reachable
path. A transfer invalidates every sender binding whose origins overlap
the transferred set. Joining a child cannot revive those names.

**Reject** this replacement for `main`. Diagnostic `E0410` points at
`alias` in `print` and traces the transfer back to `move flight`.

```finch,compile_fail
# class Flight { var remaining: Int }
# enum BookingError { case soldOut }
# func reserve(_ flight: Flight) -> Result<Int, BookingError> {
#     if flight.remaining == 0 { return .err(.soldOut) }
#     flight.remaining -= 1
#     return .ok(flight.remaining)
# }
# func gate() -> Int { 7 }
# func book(_ flight: Flight) -> Result<(Int, Int), BookingError> {
#     par let number = gate()
#     par let left = reserve(move flight)?
#     return .ok((number, left))
# }
func main() {
    let flight = Flight(remaining: 1)
    let alias = flight
    _ = book(move flight)
    print(alias.remaining)
}
```

The inner `move` consumes a parameter of `book`, so its caller must
supply exclusive ownership. Finch computes
interprocedural summaries to a fixed point, revisiting callers when
a callee’s effects grow. It also tracks which inputs may escape into
retained storage or come back through the result. An escaped alias can
rule out a subsequent transfer. Public declarations carry these facts in
[`.meta` files](modules-and-workspaces.md#ownership-across-module-boundaries).

Look for `Flight /* caller moves */` in the typed HIR dump of `book`.
The parameter of `reserve` carries no such requirement. The task boundary
belongs to `book`. Removing `move` at the call in `main` gives `E0421`,
with a secondary label at the inner transfer.

## Where the child tests the discriminant

During lowering, Finch specializes generic functions and builds a
control-flow graph for each function in its mid-level intermediate
representation (MIR). The [builder](https://github.com/withzombies/finch-lang/blob/main/crates/finch-mir/src/builder.rs)
creates a scope, two spawn sites and two lazy join slots. Each slot has
a handle, a value local and a flag recording whether the join succeeded.
On the normal path, both spawns precede the first read of `number`.

For the second child Finch generates an initializer body and a wrapper
called a *thunk*. The body returns `Result<Int, BookingError>`.
Here is the dispatch in the thunk from one MIR dump. Local and block
numbers can vary.

```text
bb1: {
  _4 = Discriminant(_3);
  switchInt(Move(_4)) -> [0: bb2, otherwise: bb3];
}
```

- **Tag 0** selects `.ok`. The thunk projects the `Int` into its return
  slot. The parent can collect it with `rt_task_join`.
- **Tag 1** selects `.err`. The thunk calls `rt_scope_signal_err` with
  the error and exits through `propagateError`. Even a parent waiting on
  `number` can now learn that the reservation failed.

For a scheduled child, the [runtime](https://github.com/withzombies/finch-lang/blob/main/crates/finch-rt/src/scope/scope.rs)
selects the first failure under the scope lock, requests sibling
cancellation and interrupts the owner. Signalling and completion are
distinct events. The child can still have cleanup to run. The parent
drains the scope before returning the winning error. Cancellation has a
separate MIR exit, `propagateCancel`.

## Ownership at the spawn site

At the second spawn, `arg[2]=transfer` identifies the capture after
the scope and thunk arguments. Automatic reference counting (ARC)
and handoff passes make releases and transfers explicit. If the first
spawn is cancelled, `book` still owns `flight` and releases it. On the
path through the second spawn, `Move` transfers that responsibility into
the argument pack. The [runtime’s pack destructor](https://github.com/withzombies/finch-lang/blob/main/crates/finch-rt/src/scope/owned_par.rs)
also covers a child that never starts.

The [MIR verifier](https://github.com/withzombies/finch-lang/blob/main/crates/finch-mir/src/verify.rs)
checks capture arity and types against the thunk parameters, rejects
still-live aliases marked for retirement and checks initialization across
incoming edges. `MIR003` reports a compiler-generated read after a move.
`E0410` diagnoses a source-level use after transfer.

## Two tags at the ABI boundary

Finch lowers verified MIR to Cranelift IR (CLIF) and emits native objects.
Search for `par_thunk` next to `rt_scope_signal_owned_err`. On macOS
arm64 the reservation thunk has this CLIF signature.

```text
function u0:0(i64, i64, i64) -> i8 apple_aarch64 {
```

The arguments are pointers to the caller’s outcome record, the scope
and the captured `Flight`. The [three-exit ABI](https://github.com/withzombies/finch-lang/blob/main/crates/finch-abi/src/status.rs)
returns a byte for normal completion (0), propagated error (1) or
cancellation (2). The outcome record has a 16-byte header followed by
payload space. The backend lowers the MIR signal to a call to
`rt_scope_signal_owned_err`, transferring the error box and its destructor
to the runtime.

Follow the sold-out path. The same failure crosses three boundaries.

| Returning from | Value or effect | ABI status |
| --- | --- | --- |
| `reserve` | Returns `.err(.soldOut)` with enum tag 1 | 0 |
| Child thunk | Tests the tag and signals the scope | 1 |
| `book` | Drains the scope and returns `.err(.soldOut)` | 0 |

Removing the `?` and collecting the whole `Result` would leave the
child on the normal return path. The parent could decide how to handle
the error without cancelling the gate lookup.

## One optimization to inspect

Save the first program as `book.finch` and use the [installed compiler](getting-started.md).

```sh
finchc dump-ast book.finch > book.ast
finchc dump-hir book.finch
finchc dump-mir book.finch > debug.mir
finchc dump-mir book.finch --release > release.mir
finchc dump-clif book.finch > book.clif
finchc run book.finch --release
```

Compare the loop in `finch_main`. Debug MIR contains `AllocClass ArrayCursor`.
In release MIR, [scalar replacement](https://github.com/withzombies/finch-lang/blob/main/crates/finch-mir/src/passes/cursor_sroa.rs)
turns that nonescaping cursor into locals for the snapshot, index and
length. Every alias must see the same index. Passing the cursor to a
callee that might retain it can prevent this optimization.

Save a copy as `serial.finch`, replace both `par let` bindings with `let`
and run `finchc interpret serial.finch --compare --stats`.
The single-task interpreter compares baseline and optimized MIR with
the same assertion settings. Here the cursor count falls from one to zero.
Run the original program natively to exercise scheduling and cancellation.
