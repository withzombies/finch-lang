# Optional, Result & Algebraic Helpers

[API reference](../api/index.md) · [`prelude`](../api/prelude.md)

Finch models absence with `Optional<T>` (`T?`), recoverable failure with `Result<T, E>`, and impossible outcomes with `Never`. There is no `null` pointer for ordinary values and no `try` / `catch` / `throws` exception mechanism.

> **Guide:** See [Enums, Optionals, and Pattern Matching](../enums-and-matching.md) and [Typed Errors with `Result` and `?`](../error-handling.md) for guided examples.

---

## `Optional<T>` (`T?`)

```finch
pub enum Optional<T> {
    case none
    case some(T)
}
```

- **Shorthand**: `T?` is identical to `Optional<T>`, and `nil` constructs `.none`.
- **Nested optionals**: `T??` distinguishes `.none` (key missing) from `.some(nil)` (key present with a `nil` value)—essential for `[K: V?]` lookups and patch decoding.
- **`Send`**: `Optional<T>` is `Send` when `T: Send`.
- **Traits**: Conforms to `Equatable`, `Hashable`, `Debug`, `Encode`, `Decode` when `T` does; always conforms to `Default` (`nil`).

### Properties and Methods

| Member | Signature | Description |
| :--- | :--- | :--- |
| `isSome` | `var isSome: Bool` | `true` when `.some(_)`, `false` when `.none`. |
| `isNone` | `var isNone: Bool` | `true` when `.none`, `false` when `.some(_)`. |
| `map` | `func map<U>(_ transform: (T) -> U) -> U?` | Applies `transform` to the wrapped value if present; propagates `nil` otherwise. Non-escaping, invoked at most once. |
| `andThen` | `func andThen<U>(_ next: (T) -> U?) -> U?` | Flat-maps a fallible optional step without introducing `U??`. Non-escaping, invoked at most once. |
| `unwrapOr` | `func unwrapOr(_ fallback: T) -> T` | Returns the wrapped value if `.some`, or `fallback` if `.none`. |

### Language Ergonomics

- **Optional chaining (`?.`)**: `user?.profile?.city` evaluates to `String?`. Reserved strictly for optionals (never `Result`).
- **Nil-coalescing (`??`)**: `name ?? "anonymous"` evaluates the right-hand side only when the left-hand side is `nil`.
- **Early exit with `guard let`**: Unwraps and shadows the optional in the enclosing scope:

```finch
func greet(_ name: String?) -> String {
    guard let name else {
        return "Hello, guest"
    }
    return f"Hello, {name}"
}
```

- **Conditional binding (`if let`) and `match`**. A further condition can test the content, and a tuple gives [each part a name](../enums-and-matching.md#naming-the-parts-of-a-tuple):

```finch
if let port = UInt16(exactly: 8080), port != 80 {
    print(port)
}
```

---

## `Result<T, E>`

```finch
pub enum Result<T, E> {
    case ok(T)
    case err(E)
}
```

Both `T` and `E` are always written explicitly.

- **`Send`**: `Result<T, E>` is `Send` when `T: Send` and `E: Send`.
- **Traits**: Conforms to `Equatable` and `Debug` when both `T` and `E` do.

### Properties and Methods

| Member | Signature | Description |
| :--- | :--- | :--- |
| `isOk` | `var isOk: Bool` | `true` when `.ok(_)`. |
| `isErr` | `var isErr: Bool` | `true` when `.err(_)`. |
| `ok` | `func ok() -> T?` | Returns `.some(value)` on `.ok(value)`, or `nil` on `.err(_)`. |
| `err` | `func err() -> E?` | Returns `.some(error)` on `.err(error)`, or `nil` on `.ok(_)`. |
| `map` | `func map<U>(_ transform: (T) -> U) -> Result<U, E>` | Transforms the `.ok` value, preserving any `.err`. Non-escaping, invoked at most once. |
| `mapError` | `func mapError<F>(_ transform: (E) -> F) -> Result<T, F>` | Transforms the `.err` value, preserving any `.ok`. Non-escaping, invoked at most once. |
| `andThen` | `func andThen<U>(_ next: (T) -> Result<U, E>) -> Result<U, E>` | Chains a second fallible operation sharing the same error type `E`. Non-escaping, invoked at most once. |
| `unwrapOr` | `func unwrapOr(_ fallback: T) -> T` | Extracts the `.ok` value or returns `fallback` on `.err`. |

### Propagating Errors with Postfix `?`

Postfix `?` unwraps `.ok(v)` or returns `.err(e)` immediately from the enclosing function returning `Result<_, E>`. Each `?` handles **one** `Result` layer.

- To access a field or method on the unwrapped value, parenthesize the propagation:

```finch
# struct User { let name: String }
# enum AppError { case notFound }
# func fetchUser(_ id: Int) -> Result<User, AppError> { .ok(User(name: "Ada")) }
func loadUserName(_ id: Int) -> Result<String, AppError> {
    let name = (fetchUser(id)?).name
    return .ok(name)
}
```

- Map domain and service errors explicitly before propagating:

```finch
# class Store { let name: String }
# impl Store { func lookup(_ id: Int) -> String { self.name } }
# enum AppError { case service(ServiceError) }
# func demo(_ service: Service<Store>, _ id: Int) -> Result<String, AppError> {
let profile = service.call { store in store.lookup(id) }
    .mapError { err in AppError.service(err) }?
# return .ok(profile)
# }
```

---

## `Never`

```finch
pub enum Never {}
```

An uninhabited enum with zero cases, representing impossible errors or diverging control flow.

- **Traits**: Conforms to `Send`, `Equatable`, `Hashable`, and `Debug`.
- **Cannot be constructed**: Calling `Never()` is a compile-time error.
- **Exhaustiveness**: A `match` on `Result<T, Never>` requires only the `.ok` arm (or an empty match on `Never` is exhaustive).
- **Service factories**: Even when a [`Service<State>`](sync.md#servicestate-structured-actors) factory cannot fail and returns `Result<State, Never>`, it still returns `.ok(state)`. Startup itself still returns `Result<Void, StartupError<Never>>` because the service scope can fail to start.

```finch
func extractInfallible<T>(_ result: Result<T, Never>) -> T {
    match result {
        case let .ok(value) => value
    }
}
```

---

## Algebraic Types & Batch Combinators (`import collections`)

```finch
import collections

func main() {
    let host: String? = .some("localhost")
    let port: Int? = .some(8080)
    let missing: Int? = nil
    precondition(collections.zipOptions(host, port).isSome)
    precondition(collections.zipOptions(host, missing).isNone)
}
```

The `collections` module adds reusable generic product/sum types and batch combinators for `Optional` and `Result`.

### `Pair<A, B>`

```finch
pub struct Pair<A, B> {
    pub let first: A
    pub let second: B
}
```

Immutable value pair (`Send` when `A: Send` and `B: Send`).

| Function | Signature | Description |
| :--- | :--- | :--- |
| `mapFirst` | `pub func mapFirst<A, B, C>(_ pair: Pair<A, B>, _ transform: (A) -> C) -> Pair<C, B>` | Returns a new pair with `first` transformed. |
| `mapSecond` | `pub func mapSecond<A, B, C>(_ pair: Pair<A, B>, _ transform: (B) -> C) -> Pair<A, C>` | Returns a new pair with `second` transformed. |
| `swapped` | `pub func swapped<A, B>(_ pair: Pair<A, B>) -> Pair<B, A>` | Returns `Pair(first: pair.second, second: pair.first)`. |

### `Either<L, R>`

```finch
pub enum Either<L, R> {
    case left(L)
    case right(R)
}
```

Two-branch disjoint sum type (`Send` when `L: Send` and `R: Send`).

| Member / Function | Signature | Description |
| :--- | :--- | :--- |
| `isLeft` | `pub func isLeft() -> Bool` | Inherent method: `true` when `.left(_)`. |
| `isRight` | `pub func isRight() -> Bool` | Inherent method: `true` when `.right(_)`. |
| `eitherLeft` | `pub func eitherLeft<L, R>(_ value: Either<L, R>) -> L?` | Extracts `.some(l)` for `.left(l)`, or `nil`. |
| `eitherRight` | `pub func eitherRight<L, R>(_ value: Either<L, R>) -> R?` | Extracts `.some(r)` for `.right(r)`, or `nil`. |
| `mapLeft` | `pub func mapLeft<L, R, T>(_ value: Either<L, R>, _ transform: (L) -> T) -> Either<T, R>` | Transforms `.left` while preserving `.right`. |
| `mapRight` | `pub func mapRight<L, R, T>(_ value: Either<L, R>, _ transform: (R) -> T) -> Either<L, T>` | Transforms `.right` while preserving `.left`. |

### `Optional` & `Result` Batch Combinators

| Function | Signature | Description |
| :--- | :--- | :--- |
| `zipOptions` | `pub func zipOptions<A, B>(_ lhs: A?, _ rhs: B?) -> (A, B)?` | Returns `.some((a, b))` when both are `.some`, else `nil`. |
| `flattenOption` | `pub func flattenOption<T>(_ nested: T??) -> T?` | Collapses `.some(.some(v))` to `.some(v)` and `.some(nil)` / `nil` to `nil`. |
| `zipResults` | `pub func zipResults<A, B, E>(_ lhs: Result<A, E>, _ rhs: Result<B, E>) -> Result<(A, B), E>` | Combines two results into a tuple `(A, B)`, returning the first `.err` if either failed. |
| `collectResults` | `pub func collectResults<T, E>(_ results: [Result<T, E>]) -> Result<[T], E>` | Collects all `.ok` values in order, short-circuiting on the first `.err`. |
| `partitionResults` | `pub func partitionResults<T, E>(_ results: [Result<T, E>]) -> ([T], [E])` | Splits an array of results into `(oks, errs)` preserving input order. |

```finch
import collections

let batch: [Result<Int, String>] = [.ok(1), .err("bad"), .ok(3), .err("eof")]
let (values, errors) = partitionResults(batch)
assert(values == [1, 3])
assert(errors == ["bad", "eof"])
```
