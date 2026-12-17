# Values, optionals, and guard

## Start with a value

```finch
struct Batch {
    let id: Int
    var samples: [Int]
}

let original = Batch(id: 7, samples: [10, 20])
var edited = original
edited.samples = edited.samples.appending(30)
```

Reading `original.samples` still yields [10, 20]. A struct copy copies its
fields according to their types. Arrays and strings behave like values even
when the implementation shares backing storage. A class field copies an
identity reference. Two copies of a struct containing the same class can
therefore observe changes to that object.

`let` fixes a binding and prevents mutation through a value path. It does
not freeze a referenced object. A `var` must be initialized on every path
before a read. Parameters are immutable bindings. Write parameter and result
types on named functions. An omitted result means `Void`. Infer locals from
their initializers. Evaluate arguments left to right. Use the declared
[argument labels](calls.md) and name fields at record construction.

**Reject** `original.samples = edited.samples` because the path starts at an
immutable value. Also reject `edited.id = 8` because that field is immutable.

Use `let next = edited.copy(id: 8)` to construct a new batch with the
edited samples and a different ID. Struct methods receive an immutable
`self`. The caller can [assign a replacement](construction.md) explicitly.

## Class copies preserve identity

```finch
class Counter {
    var count: Int
}

let first = Counter(count: 0)
let second = first
second.count = 1
print(first.count)
```

This prints 1. Classes have no inheritance. An instance can have aliases
in its owning task but cannot be shared across tasks.
Both bindings refer to the same object. **Reject** rebinding
`second` because it is a `let`. With a struct, the assignment to the field
would itself require a `var` binding and would change only that copy.
A struct containing a counter copies the reference when the struct is
copied. Value semantics apply field by field.

## Make absence a case

`T?` abbreviates `Optional<T>` with cases `.none` and `.some(T)`.
`nil` means `.none` where an optional type is expected. There is no implicit
null for classes, collections, or trait values. A missing key and a key
whose value is zero must be distinguishable.

```finch
enum Lookup<T> {
    case found(T)
    case absent
    case stale(T, Int)
}

func usable(item: Lookup<Int>) -> Int? {
    return match item {
        case let .found(value) => .some(value)
        case .absent => .none
        case .stale(_, _) => .none
    }
}
```

`match` evaluates its subject once. The first matching arm produces the
result. Arms must agree on a type. On macOS arm64, `match` supports case
constructors, nested payload patterns, boolean/integer/string/nil literals,
bindings, `_`, `|` or-patterns, arm guards (`if cond`), and multi-statement
block `{ ... }` arm bodies. Check coverage recursively. For open domains
such as integers require a binding or wildcard. Reject unreachable arms.
Avoid wildcards for closed enums when a new case should prompt a review.

```finch
func classify(_ code: Int) -> String {
    return match code {
        case 0 => {
            let tag = "ok"
            tag
        }
        case 1 | 2 => "retry"
        case n if n < 0 => "invalid"
        case _ => "unknown"
    }
}
```

Expect `classify(0)` to return `"ok"`, `classify(2)` to return `"retry"`,
and `classify(-3)` to return `"invalid"`. Use `|` to combine alternative
patterns in a single arm (`,` separates tuple pattern elements or, optionally,
adjacent arms). A block body `{ ... }` evaluates its statements in order and
yields its final expression.

**Reject** a match on `Lookup<Int>` with only `.found` and `.absent`.
Report the missing pattern `.stale(_, _)`. A later addition of
`.forbidden` should make `usable` fail to compile until it handles that case.
Also **reject** an arm whose body type disagrees with the other arms, or an
arm placed after a wildcard `_` (unreachable match arm).

When no surrounding type annotation fixes a generic enum's type arguments,
write an explicit generic specialization before the dot:

```finch
let direct = Result<Int, Never>.ok(42)
```

Expect `direct` to have type `Result<Int, Never>`. **Reject** `let direct = .ok(42)`
with no contextual type, because the compiler cannot infer the error type.

## Never has no cases

**Decision.** Implemented on macOS arm64. The standard library declares
`Never` as an empty enum.

```finch
pub enum Never {}
```

`Void` has one value, `()`. A function returning `Void` can finish
normally. A function returning `Never` cannot finish normally because
there is no value it could return.

```finch
let answer: Result<Int, Never> = .ok(42)
let missing: Result<Int, Void> = .err(())
```

`answer` can only hold a success. `missing` can report a failure
without explaining why. **Reject** `Never()` because the enum has no
constructor. Also reject `.err(())` for `Result<Int, Never>` because
`()` has type `Void`, and reject returning normally from a function declared
`-> Never`.

### Transitive uninhabited exhaustiveness

The exhaustiveness checker tracks uninhabited types transitively across
enums and tuples. A variant whose payload is `Never`—or any type whose own
cases are all uninhabited—cannot be constructed at runtime. An exhaustive
`match` omits uninhabited variants directly, including `Result<T, Never>.err`
and [`StartupError<Never>.initialization`](state.md#when-the-factory-cannot-fail):

```finch
func unwrapInfallible(_ outcome: Result<Int, Never>) -> Int {
    return match outcome {
        case let .ok(value) => value
    }
}

func startupServiceError(_ failure: StartupError<Never>) -> ServiceError {
    return match failure {
        case let .service(err) => err
    }
}
```

Expect `unwrapInfallible(Result<Int, Never>.ok(42))` to return `42` and
`startupServiceError(.service(.closed))` to return `.closed`. Both
matches are exhaustive with a single arm because `.err(Never)` and
`.initialization(Never)` have no runtime values.

**Reject** adding `case .err(_) => 0` to `unwrapInfallible` or
`case .initialization(_) => .closed` to `startupServiceError`: the checker
diagnoses each as an unreachable match arm (`E0310`).

The ordinary [sharing rules](markers.md) derive `Send` for `Never`.
This lets an [infallible service factory](state.md#when-the-factory-cannot-fail)
use the same generic signature as a fallible one.

## Keep the name after unwrapping

```finch
func display(_ score: Int?) -> String {
    guard let score else { return "No score" }
    guard score >= 0 else { return "Invalid score" }
    return format(score)
}
```

The guard evaluates its input once. `guard` accepts boolean conditions
(`guard cond else { ... }`), optional bindings (`guard let score else`),
and comma-separated chains (`guard let score, score >= 0 else { ... }`).
In the failure block of `guard let`, the original `score: Int?` is still in
scope. The `else` block must exit the enclosing scope, for example by
returning from the function or continuing a loop. **Reject** a failure
block that only logs and falls through, and **reject** a non-`Bool`
expression in a boolean `guard` condition.

On success, `score` now names an immutable `Int`. The original optional
cannot be named through `score` for the rest of this scope. The checker
uses distinct local IDs for the two bindings. Preexisting aliases retain
their original types and isolation restrictions. Shadowing a name
cannot undo a transfer or invalidate an existing capture.

Use `guard let score = lookup(for: id) else { return "No score" }` when
introducing a binding from an expression. Prefer the short form when
the optional is already bound under the desired name. `??` supplies a
fallback expression only when the optional is empty. An absent score
and a failed query are different cases in the [error design](errors.md).

## Bind only inside a branch

```finch
func showScore(_ primary: Int?, _ fallback: Int?) -> String {
    if let primary {
        return "Primary: \(primary)"
    } else if let fallback {
        return "Fallback: \(fallback)"
    } else if primary == nil {
        return "Empty"
    } else {
        return "Unreachable"
    }
}
```

Inside each `if let` or `else if let` branch, the bound name holds the
unwrapped `Int`. After the branch—and inside later `else if` or `else`
clauses—the original `Int?` is visible again. Expect `showScore(.some(9), nil)`
to return `"Primary: 9"` and `showScore(nil, .some(4))` to return
`"Fallback: 4"`. **Reject** using `fallback` as an `Int` inside the
subsequent `else` branch because its unwrapped binding is scoped strictly
to the `else if let` block.

Use `guard let` when the remaining code needs the unwrapped binding. Use
`case let` in a `match` when the shape of an enum matters, as in
`case let .found(value)` above. The binding belongs to the matching arm
and never leaks into the next arm.

## Optional chaining

For an optional receiver, `?.` skips the access and yields `nil` when
the receiver is absent. A member of nonoptional type `T` gives a
result of type `T?`. If the member already returns an optional,
keep its type and pass its value through unchanged.

```finch
struct User {
    let nickname: String?
}

func displayName(_ user: User?) -> String {
    let name = user?.nickname
    return name ?? "Guest"
}
```

Here `name` has type `String?`. Expect `"Guest"` for both an absent
user and a user with no nickname. A nickname of `.some("Ada")` gives
`"Ada"`. To distinguish the two reasons for absence, unwrap `user`
with `guard let` before reading the field.

Chaining adds no layer to an already optional member. A field of
type `String??` still yields `String??`, preserving `.some(nil)` on a
present receiver. [Dictionary lookup](everyday.md#dictionary-writes-and-removal)
still adds its own layer for key presence.

**Reject** `let name: String = user?.nickname` because the chain can
yield `nil`.

Prefix `!x` and postfix `x!` are disambiguated by whitespace (implemented
on macOS arm64):

- Prefix `!x` negates a `Bool` expression (for example, `!user.active`).
- Postfix `x!` with **no leading whitespace** before `!` force-unwraps an
  optional `T?` and traps on `nil` (for example, `user!.nickname`).

```finch
func activeNick(_ user: User?, _ active: Bool) -> String {
    if !active { return "Inactive" }
    return user!.nickname ?? "Guest"
}
```

Expect `activeNick(nil, false)` to return `"Inactive"` and
`activeNick(.some(User(nickname: .some("Ada"))), true)` to return `"Ada"`.
**Reject** `user !` with a space before `!` as a postfix force-unwrap:
whitespace prevents `!` from attaching as a postfix operator. Also
**reject** prefix `!42` (requires `Bool`) and postfix `active!` (requires
an optional `T?`). Neither `!` nor `?.` handles a failed query. See the
[punctuation rules](errors.md#where-question-marks-collide) for a
fallible query returning an optional.

For the prototype, `Int` is a signed 64-bit integer. Ordinary arithmetic
overflow and out-of-range array indexing trap consistently across build
modes. Use [wrapping operators](everyday.md) to request modular arithmetic.
A fatal trap terminates the process without a cleanup guarantee.
Ordinary errors and cancellation have [specified cleanup](parallel.md).
Use [checked methods](everyday.md#recovering-from-overflow) to handle
overflow as absence or [saturating methods](everyday.md#saturating-at-an-integer-limit)
to clamp the result to the integer range.
