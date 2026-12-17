# Typed failures and optional chaining

Use `Result<T, E>` for every fallible signature. Spell out both the success
and error types. Construct results with `.ok(value)` and `.err(reason)`.
A function can also return an existing result of the right type directly.
There is no implicit wrapping, default error type, or alternative result
notation. Finch has no `try`, `catch`, `throw`, or `throws`.

Prefer a named enum when outcomes call for different responses.
For example, [`CancellationError<E>`](tasks.md#cancelling-one-operation)
lets a caller dismiss a cancelled request or report an operation
failure with its original cause. Use an optional for simple absence.

```finch
enum Result<T, E> {
    case ok(T)
    case err(E)
}
```

## Inferring the error of a success

**Decision.** Apply the ordinary rule for generic parameters to
`Result<T, E>`. Infer `E` from context or require an annotation.
See [inline factories](state.md#when-does-startup-need-an-annotation).

```finch
func cachedAnswer() -> Result<Int, DbError> {
    .ok(42)
}
```

Here `.ok(42)` has type `Result<Int, DbError>`. The function signature
settles both parameters. The absence of an `.err` branch says nothing
about the declared error type.

Use the argument types, closure returns and expected result, including
the exact error required by `?`. If `E` remains unknown, report it
at the call. `Never` has no special inference rule.

**Reject** `let answer = .ok(42)`. In isolation, the case name
supplies no enum type. A library enum could also have an `ok` case.
Write `let answer: Result<Int, Never> = .ok(42)` for an infallible
result.

## Where question marks collide

Assume `fetchUser()` returns `Result<User, DbError>`. To propagate the
error and read a member of the successful value, group the propagation.

```finch
func userName() -> Result<String, DbError> {
    return .ok((fetchUser()?).name)
}
```

Read this from the inside out. Evaluate `fetchUser()` once. On failure,
return `.err(reason)` through the enclosing function's cleanup path.
On success, the parenthesized expression produces a `User`. Read its
`name` and return `.ok(name)`.

| Form | Meaning |
| --- | --- |
| `User?` | An optional type |
| `user?.name` | Optional chaining on a `User?` |
| `name ?? "Guest"` | A fallback for absence |
| `fetchUser()?` | Propagate an error and yield the success payload |
| `(fetchUser()?).name` | Read a member after propagation |

The parser recognizes `?.` and `??` before bare postfix `?`. Require
parentheses around a propagated expression before member access.
Whitespace cannot substitute for grouping. The type checker never
reinterprets a chain as propagation based on the callee's return type.

**Reject** `fetchUser()?.name` for this signature. The chain expects an
optional and receives a result. Suggest `(fetchUser()?).name` or binding
the user first. Also reject a bare `user?` on an optional and
`return user.name` in a function returning `Result<String, DbError>`.
The latter needs an explicit `.ok`.

## When success can mean absence

Suppose `findUser(for:)` returns `Result<User?, DbError>`. The postfix
operator handles only the outer result. The success value is still
optional. Prefer a [local binding](values.md#keep-the-name-after-unwrapping)
over stacked punctuation.

```finch
func displayName(for id: Int) -> Result<String, DbError> {
    let user = findUser(for: id)?
    guard let user else { return .ok("Guest") }
    return .ok(user.name)
}
```

Only a successful lookup that finds no user returns `.ok("Guest")`.
A failed lookup returns the database error. Use `if let` when the value
is needed only inside one branch. To handle all three outcomes locally,
match the original result without propagating it.

```finch
func describeUser(for id: Int) -> String {
    return match findUser(for: id) {
        case let .ok(.some(user)) => user.name
        case .ok(.none) => "Guest"
        case let .err(reason) => describe(reason)
    }
}
```

A `case let` introduces immutable payload bindings for that arm alone.
A case that binds nothing needs no `let`. Exhaustiveness covers both
the result and the nested optional.

## Result methods

**Decision.** These four standard library methods operate on the
outermost `Result<T, E>`. The signatures below belong to that type.

```finch
pub func map<U>(_ transform: (T) -> U) -> Result<U, E>
pub func mapError<F>(_ transform: (E) -> F) -> Result<T, F>
pub func andThen<U>(_ next: (T) -> Result<U, E>) -> Result<U, E>
pub func unwrapOr(_ fallback: T) -> T
```

| Method | On `.ok(value)` | On `.err(reason)` |
| --- | --- | --- |
| `map` | Return `.ok(transform(value))` | Preserve the error |
| `mapError` | Preserve the value | Return `.err(transform(reason))` |
| `andThen` | Return `next(value)` directly | Preserve the error |
| `unwrapOr` | Return `value` | Return `fallback` |

Invoke each selected closure once on the caller's task. Skip it on
the other branch. No method retains the closure. The fallback is an
ordinary argument, so evaluate it once even on success. Use `match`
when computing a fallback should happen only on failure.

```finch
func parseOrderID(_ text: String) -> Result<OrderID, ImportError> {
    let parsed = parseRow(text).mapError { reason in
        ImportError.parse(reason)
    }
    let checked = parsed.andThen { row in validate(row) }
    return checked.map { order in order.id }
}
```

Assume `parseRow` returns `Result<Row, ParseError>` and `validate`
returns `Result<Order, ImportError>`. A malformed row yields
`.err(.parse(reason))` and skips validation. A failed validation keeps
its own error. Only a valid order reaches the final projection.

```finch
let count: Result<Int, ParseError> = .ok(21)
let doubled = count.map { value in value * 2 }
assert(doubled.unwrapOr(0) == 42)
```

**Reject** `parseRow(text).andThen { row in validate(row) }` with
those same signatures. The receiver fixes `E` to `ParseError` while
the closure returns `ImportError` as its error. Convert explicitly.
Using `map` with a fallible closure preserves both result layers.
[Service calls](state.md#domain-failures) illustrate why that matters.

## Lowering propagation

Evaluate the operand once. On `.ok(value)`, yield the payload using
ordinary value and reference semantics. On `.err(reason)`, prepare the
enclosing function's error return and branch through its normal
[cleanup blocks](mir.md).
Require the same error type. Convert errors explicitly with `match`
or `mapError`. Reject propagation in a function returning a plain value.
In a closure, the return target is the closure, subject to its own result
type. In `scoped { ... } onExit: { ... }`, a body returning early via
`?` still runs [cleanup](scoped.md) before the caller sees the result.
An outer `?` after the last block applies to the complete call. Reject
propagation from the infallible `onExit` block. A parallel initializer
needs its own rule below.

## Propagation in parallel work

One child waits on a socket. A second child fails immediately. The
parent reads the first binding before the second. Treating every error
as plain data can leave the parent waiting indefinitely. Treating every
result as a scope failure makes it hard to collect partial successes.

```finch
par let user = fetchUser(for: id)?
par let cart = fetchCart(for: id)?
return .ok(Checkout(user: user, cart: cart))
```

If the cart call returns `.err(reason)`, its `?` immediately signals the
scope to cancel unfinished siblings and wake the parent. This happens
even if the parent is waiting for `user` and never reads `cart`. The
parent observes the failure at its next cancellation check or join,
including [an unrelated wait inside a helper](parallel.md#what-if-the-parent-is-waiting-elsewhere).
The scope waits for cleanup before propagating `.err(reason)`.
Sibling cancellation cannot replace that error.

The compiler checks the propagated error type against the enclosing
function. Both stored results and propagated errors must satisfy
[isolation](isolation.md) before crossing tasks.

A batch that needs partial answers would instead collect the two values.

```finch
par let user = fetchUser(for: id)
par let cart = fetchCart(for: id)
return Batch(user: user, cart: cart)
```

Here both fields store results. If the cart fails, the user fetch keeps
running. A deadline can still cancel the whole batch. The difference is
visible at the declarations, without changing the return type of either
fetch function.

## Cleanup belongs to the owner

Each exit releases the live local references. An alias of a
[resource handle](resources.md) can keep it alive. A scoped operation
such as `mutex.withLock` installs its own unlock before invoking user
code. Unlock on success, early return, failure, or cancellation. Never
wait on children that need the held lock. A resource needing fallible
work such as commit exposes an explicit operation whose result must be
handled. A bounded fallback can relinquish or invalidate the resource.
ARC and eventual cycle collection cannot guarantee timely shutdown.

Cancellation is a separate control-flow edge. An ordinary match or error
handler cannot swallow it. Only the matching operation boundary turns
its own cancellation request into `.err(.cancelled)` or its own timer
expiry into `.err(.expired)`. A failure returned as data takes the normal
return path. The compiler may split that path into success and error
branches as an optimization.
