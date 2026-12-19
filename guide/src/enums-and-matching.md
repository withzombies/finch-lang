# Enums, Optionals, and Pattern Matching

Finch uses algebraic `enum` types, explicit optionals (`T?`), and exhaustive `match` expressions to make every branch and edge case visible to the compiler.

## Enums with payloads

An `enum` defines a closed set of cases, each of which may carry associated payload values:

```finch
pub enum JobStatus: Equatable, Debug {
    case queued
    case running(Int)
    case completed(Int)
    case failed(String)
}
```

When the expected enum type is known from context (such as a function return type, parameter type, or variable annotation), use **leading-dot syntax** instead of repeating the enum name:

```finch
# pub enum JobStatus: Equatable, Debug {
#     case queued
#     case running(Int)
#     case completed(Int)
#     case failed(String)
# }
func startStatus(for worker: Int) -> JobStatus {
    if worker <= 0 {
        return .queued
    }
    return .running(worker)
}
```

### Naming payload values

Use labels to distinguish values of the same type. Supply them in order
when constructing the case. A pattern binds the values by position, so
you can choose local names.

```finch
enum Trip {
    case route(from: String, to: String)
}

func main() {
    let trip: Trip = .route(from: "Cork", to: "Dublin")
    match trip {
        case let .route(start, end) => precondition(start == "Cork" && end == "Dublin")
    }
}
```

**Reject** `Trip.route("Cork", "Dublin")` because the declaration requires
`from:` and `to:`. Each label must be unique. Labels also name the
[encoded fields](json-and-rust-interop.md#enum-cases-on-the-wire).

## Exhaustive `match` expressions

`match` inspects a value and branches on its structure. It is an expression, so you can assign its result directly to a binding or return it from a function:

```finch
# pub enum JobStatus: Equatable, Debug {
#     case queued
#     case running(Int)
#     case completed(Int)
#     case failed(String)
# }
func describe(_ status: JobStatus) -> String {
    return match status {
        case .queued => "waiting in queue"
        case let .running(workerId) => "running on worker #\(workerId)"
        case let .completed(items) => "finished \(items) items"
        case let .failed(reason) => "failed: \(reason)"
    }
}
```

Every `match` must be **exhaustive**: if you add a new `case` to `JobStatus`, the compiler points to every `match` expression that needs to handle it.

### Or-patterns, wildcards, and multi-statement arms

Combine multiple cases that share one branch with `|`, ignore values with `_`, and use `{ ... }` when an arm needs multiple statements:

```finch
# pub enum JobStatus: Equatable, Debug {
#     case queued
#     case running(Int)
#     case completed(Int)
#     case failed(String)
# }
enum HttpMethod {
    case get
    case head
    case post
    case put
    case delete
}

func isReadOnly(_ method: HttpMethod) -> Bool {
    return match method {
        case .get | .head => true
        case .post | .put | .delete => false
    }
}

func logStatus(_ status: JobStatus) {
    match status {
        case let .failed(reason) => {
            print("ERROR: \(reason)")
        }
        case _ => {
            print("status ok")
        }
    }
}
```

### Nested pattern matching

Patterns compose cleanly across nested enums, tuples, and `Result` / `Optional` values:

```finch
# func describeOutcome(_ outcome: Result<String?, String>) -> String {
match outcome {
    case let .ok(.some(name)) => "found \(name)"
    case .ok(.none) => "not found"
    case let .err(reason) => "error: \(reason)"
}
# }
```

## Optionals (`T?`)

Finch has no null references for ordinary types. A value that might be absent is written `T?` (shorthand for `Optional<T>`), which is an enum with two cases: `.some(T)` and `.none` (also written `nil`):

```finch
let present: String? = .some("Ada")
let missing: String? = nil
```

You cannot use a `String?` where a `String` is expected without explicitly handling the `nil` case. Finch offers five ergonomic tools for unwrapping optionals.

### 1. `guard let` with shadowing

`guard let` unwraps an optional for the rest of the enclosing scope and forces an early exit (`return`, `break`, or `continue`) when the value is `nil`. Writing `guard let name else` unwraps `name` and shadows the optional binding with the non-optional value:

```finch
func formatBadge(_ nickname: String?) -> String {
    guard let nickname else {
        return "[guest]"
    }
    // `nickname` has type `String` here
    return "[\(nickname)]"
}
```

You can also bind a new name: `guard let user = lookupUser(id) else { return nil }`.

### 2. `if let` and `else if let`

Use `if let` when the unwrapped value is only needed inside one branch:

```finch
func greetIfPresent(_ name: String?, fallback: String?) {
    if let name {
        print("Hello, \(name)!")
    } else if let fallback {
        print("Hello, \(fallback)!")
    } else {
        print("Hello, traveler!")
    }
}
```

### 3. `while let`

Use `while let` to pull values until a source returns `nil` (for example, draining a custom cursor):

```finch
# class DemoCursor {
#     var remaining: Int
# }
# impl DemoCursor {
#     func next() -> Int? {
#         if self.remaining <= 0 { return nil }
#         self.remaining -= 1
#         return .some(self.remaining)
#     }
# }
# func process(_ item: Int) { let _ = item }
# let cursor = DemoCursor(remaining: 2)
while let item = cursor.next() {
    process(item)
}
```

### 4. Optional chaining (`?.`)

`?.` calls a method or reads a property only when the receiver is `.some`, short-circuiting to `nil` otherwise:

```finch
struct User {
    let displayName: String
}

func upperName(_ user: User?) -> String? {
    user?.displayName?.uppercased()
}
```

The receiver runs once. If it is missing, Finch skips the arguments as
well. A member that already returns `T?` leaves the whole expression
with type `T?`. A member returning `T` gives you `T?` too.

```finch
struct Order { let total: Int }

func main() {
    var quotes = 0
    let quote = { () -> Int in
        quotes += 1
        return 25
    }
    let missing: Order? = nil
    let original: Order? = .some(Order(total: 10))
    let skipped = missing?.copy(total: quote())
    let updated = original?.copy(total: quote())
    assert(skipped.isNone && quotes == 1)
    assert(updated?.total == .some(25))
    assert(original?.total == .some(10))
}
```

**Reject** `count?.0` for `count: Int?`. The value inside the optional is
an integer. Only a tuple has a positional member such as `.0`.

Notice that `?.` is reserved strictly for optionals. For `Result<T, E>` propagation, see [Typed Errors with `Result` and `?`](error-handling.md).

### 5. Nil-coalescing (`??`) and `.unwrapOr(...)`

Provide a default value when an optional is `nil` with `??` (or `.unwrapOr(...)`):

```finch
# let configuredHost: String? = nil
# let optionalLabel: String? = .some("web")
let host = configuredHost ?? "127.0.0.1"
let label = optionalLabel.unwrapOr("unnamed")
```

You can also transform the inner value of an optional without unwrapping it manually using `.map`:

```finch
# let optionalName: String? = .some("Finch")
let length: Int? = optionalName.map { name in name.count }
```

For the complete `Optional<T>` API and algebraic helpers (`Pair`, `Either`, and batch combinators via `import collections`), see [Optional, Result & Algebraic Helpers](stdlib/option-and-result.md).

Next, learn how Finch handles recoverable failures with typed errors in [Typed Errors with `Result` and `?`](error-handling.md).
