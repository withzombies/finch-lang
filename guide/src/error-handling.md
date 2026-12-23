# Typed Errors with `Result` and `?`

Finch represents recoverable errors as ordinary values of type `Result<T, E>`. There are no exceptions and no `try`, `catch`, `throw`, or `throws` keywords.

## `Result<T, E>`

Both type parameters are always written explicitly: `T` is the success value and `E` is the error type. Construct results with `.ok(value)` and `.err(error)`:

```finch
pub enum ParsePortError: Equatable, Debug {
    case empty
    case outOfRange(Int)
}

pub func validatePort(_ raw: Int) -> Result<Int, ParsePortError> {
    if raw < 1 || raw > 65535 {
        return .err(.outOfRange(raw))
    }
    return .ok(raw)
}
```

When a function returns `Result<T, E>`, the caller sees every failure mode right in the signature and can inspect it with `match`:

```finch
# pub enum ParsePortError: Equatable, Debug {
#     case empty
#     case outOfRange(Int)
# }
# pub func validatePort(_ raw: Int) -> Result<Int, ParsePortError> {
#     if raw < 1 || raw > 65535 { return .err(.outOfRange(raw)) }
#     return .ok(raw)
# }
match validatePort(8080) {
    case let .ok(port) => print(f"listening on :{port}")
    case .err(.empty) => print("no port supplied")
    case let .err(.outOfRange(bad)) => print(f"invalid port: {bad}")
}
```

## Propagating errors with postfix `?`

In functions that themselves return `Result<U, E>`, postfix `?` unwraps `.ok(value)` or returns `.err(error)` immediately to the caller:

```finch
# pub enum ParsePortError: Equatable, Debug {
#     case empty
#     case outOfRange(Int)
# }
# pub func validatePort(_ raw: Int) -> Result<Int, ParsePortError> {
#     if raw < 1 || raw > 65535 { return .err(.outOfRange(raw)) }
#     return .ok(raw)
# }
struct Endpoint {
    let host: String
    let port: Int
}

func buildEndpoint(host: String, rawPort: Int) -> Result<Endpoint, ParsePortError> {
    if host.isEmpty {
        return .err(.empty)
    }
    let port = validatePort(rawPort)?
    return .ok(Endpoint(host: host, port: port))
}
```

### Chaining after `?`

Finch keeps optional chaining (`?.`) and result propagation (`?`) visually distinct. To access a property or call a method on the unwrapped value of a `Result`, parenthesize the propagation expression:

```finch
# struct User { let name: String }
# enum DbError { case notFound }
# func fetchUser(_ id: Int) -> Result<User, DbError> { .ok(User(name: "Ada")) }
func userName(for id: Int) -> Result<String, DbError> {
    let name = (fetchUser(id)?).name
    return .ok(name)
}
```

Each `?` unwraps exactly one `Result` layer. If an expression returns `Result<Result<T, E>, E>`, apply `?` once per layer or flatten explicitly.

### Propagation in parallel work (`par let`)

When you place `?` on a `par let` binding:

```finch
# struct Trip { let city: String }
# enum CostError { case unavailable }
# func flight(_ trip: Trip) -> Result<Int, CostError> { .ok(200) }
# func hotel(_ trip: Trip) -> Result<Int, CostError> { .ok(150) }
func quote(for trip: Trip) -> Result<Int, CostError> {
    par let air = flight(trip)?
    par let room = hotel(trip)?
    return .ok(air + room)
}
```

If `hotel(trip)` fails while `flight(trip)` is still running, `?` immediately requests cancellation of the sibling task and wakes the parent — even before `air` is read — and waits for all sibling cleanup to finish before returning the error. Without `?`, `par let` leaves the `Result` as ordinary data for you to inspect later.

## Printing an error

Put an error in an f-string to describe it to a person. Every error type
in the standard library works this way. Use `!r` to see the case and its
payload while debugging.

```finch
import strings

func main() {
    if let error = strings.parseInt("12x").err() {
        assert(f"cannot read the count: {error}" == "cannot read the count: invalid digit \"x\"")
        assert(f"{error!r}" == "ParseIntError.invalidDigit(\"x\")")
    }
}
```

Give your own error the same behavior. Derive `Debug` and implement
`Display`. Start in lower case, leave off the final period and name the
value that caused the failure. Put a wrapped error in the text too, so
its cause is not lost.

```finch
import fs

enum ImportError: Debug {
    case unreadable(fs.FsError)
    case tooManyRows(Int)
}

impl Display for ImportError {
    func description() -> String {
        match self {
            case let .unreadable(error) => f"cannot read the import: {error}"
            case let .tooManyRows(count) => f"import has {count} rows"
        }
    }
}

func main() {
    assert(f"{ImportError.tooManyRows(9000)}" == "import has 9000 rows")
    assert(f"{ImportError.unreadable(.notFound("a.csv"))}".contains("a.csv"))
}
```

**Reject** an error with no `Display` in a plain field, with `E0398`.
The label names the field and suggests an implementation or `!r`.

```finch,compile_fail
enum ImportError: Debug { case empty }
func main() { print(f"{ImportError.empty}") }
```

Finch prints everything unless a value is explicitly secret. Passwords in
database and Redis settings, TLS private keys and the key types in `crypto`
print as `[REDACTED]`. So do the values of four HTTP headers in their debug
form: `Authorization`, `Cookie`, `Proxy-Authorization` and `Set-Cookie`.
Any other header is printed unless you [give its value as a
`mem.Secret`](stdlib/tls-and-http.md#hide-a-header-from-debug-output). A token
in a URL is printed, and an error repeats the text it was given. If your own type holds a secret, write its `Debug`
by hand and leave that field out.

```finch
struct Login {
    let user: String
    let password: String
}

impl Debug for Login {
    func debugDescription() -> String {
        f"Login(user: {self.user!r}, password: [REDACTED])"
    }
}

func main() {
    let login = Login(user: "ada", password: "swordfish")
    assert(f"{login!r}" == "Login(user: \"ada\", password: [REDACTED])")
}
```

## Returning an error from `main`

A command can use `?` all the way up to `main`. At the program boundary,
Finch translates `Result<T, E>` into an exit status. Success gives the
shell status `0`. Failure writes the error to standard error and gives
the shell status `1`. A script can check the status while reading ordinary
output from stdout.

```finch
func reserve(_ seats: Int) -> Result<Void, String> {
    if seats < 1 { return .err("Choose at least one seat") }
    return .ok(())
}

func main() -> Result<Void, String> {
    reserve(2)?
    print("Reserved")
    return .ok(())
}
```

This prints `Reserved` and succeeds. Change the argument to `0` and
the command writes `Choose at least one seat` to stderr. The `?` ends
`main` before it can print `Reserved`. For a domain error, implement
`Display` to choose the message. Library errors already have one, so an
`IOError` for a missing file ends the command with `not found`. An error without `Display` shows its
`Debug` text, and one with neither shows only the name of its type.

**Reject** propagating a `String` error into a function that promises
`IOError`. The entry point follows the ordinary error type rules.

```finch,compile_fail
func reserve() -> Result<Void, String> { .err("Sold out") }
func main() -> Result<Void, IOError> {
    reserve()?
    return .ok(())
}
```

## Transforming results with standard methods

`Result<T, E>` provides four combinators in the standard library for concise, readable error pipelines:

- **`map`** — transforms the `.ok` value while leaving `.err` untouched.
- **`mapError`** — converts one error type into another across module boundaries.
- **`andThen`** — chains another fallible operation returning `Result<U, E>`.
- **`unwrapOr`** — extracts the `.ok` value or falls back to a default.
- **`ok()`** — converts `Result<T, E>` to `T?`, returning `.some(value)` on `.ok` and `nil` on `.err`.
- **`err()`** — converts `Result<T, E>` to `E?`, returning `.some(error)` on `.err` and `nil` on `.ok`.

```finch
# pub enum ParsePortError: Equatable, Debug {
#     case empty
#     case outOfRange(Int)
# }
# pub func validatePort(_ raw: Int) -> Result<Int, ParsePortError> {
#     if raw < 1 || raw > 65535 { return .err(.outOfRange(raw)) }
#     return .ok(raw)
# }
pub enum ConfigError: Equatable, Debug {
    case badPort(ParsePortError)
    case readFailed(String)
}

func loadPort(_ raw: Int) -> Result<Int, ConfigError> {
    validatePort(raw).mapError { err in ConfigError.badPort(err) }
}

func describePort(_ raw: Int) -> String {
    let formatted = validatePort(raw)
        .map { port in f"port={port}" }
        .unwrapOr("port=default")
    return formatted
}
```

Use `.ok()` and `.err()` when bridging a `Result<T, E>` into `if let`, `guard let`, or `??` without a full `match`:

```finch
func main() {
    let parsed: Result<Int, String> = .ok(8080)
    let failed: Result<Int, String> = .err("invalid port")

    assert(parsed.ok() == .some(8080))
    assert(parsed.err() == nil)
    assert(failed.ok() == nil)
    assert(failed.err() == .some("invalid port"))
    assert((failed.ok() ?? 80) == 80)
}
```

### Mapping error layers explicitly

Finch does not perform implicit error conversions on `?`. When a function calls subsystems with different error enums (for example, `IOError` and `JsonError`), wrap them in a domain error enum and map explicitly with `.mapError`:

```finch
import json

pub enum LoadError {
    case io(IOError)
    case json(JsonError)
}

# struct Settings: Decode { let host: String }
# func readTextFile(_ path: String) -> Result<String, IOError> {
#     .ok(#"{"host":"localhost"}"#)
# }
func loadSettings(from path: String) -> Result<Settings, LoadError> {
    let text = readTextFile(path).mapError { e in LoadError.io(e) }?
    let decoded: Result<Settings, JsonError> = json.decode(text)
    let settings = decoded.mapError { e in LoadError.json(e) }?
    return .ok(settings)
}
```

This makes every error conversion searchable and keeps stack boundaries clear.

## Impossible errors with `Never`

The standard library defines an empty enum called `Never` that has **no cases** and therefore cannot be constructed.

`Never` is used wherever a generic API accepts an error type parameter, but your particular operation cannot fail — for example, a `Service` factory whose initialization is infallible:

```finch
# class ProfileCache { var entries: [String: String] }
func makeCache() -> Result<ProfileCache, Never> {
    .ok(ProfileCache(entries: [:]))
}
```

Notice two handy rules about `Never`:

1. A function returning `Result<T, Never>` still returns `.ok(value)`.
2. The compiler understands **transitive uninhabited exhaustiveness**: in a `match` on `Result<Int, Never>`, you only need to write the `.ok` arm — the `.err` case cannot happen. Similarly, when matching `StartupError<Never>`, you do not need to write an arm for `.initialization(_)` because no `Never` value can exist (in fact, writing an unreachable arm for an uninhabited case is rejected by the compiler).

```finch
func unwrapInfallible(_ res: Result<Int, Never>) -> Int {
    return match res {
        case let .ok(value) => value
    }
}
```

## Recoverable errors vs. programmer bugs

Use `Result<T, E>` for anything that can fail at runtime due to input, I/O, networking, cancellation, or external services. Reserve `assert(_:)` and `precondition(_:)` from the [prelude](stdlib/prelude.md) for internal invariants and programmer bugs that should trap immediately rather than propagate. For all `Result<T, E>` combinators and `Never` details, see [Optional, Result & Algebraic Helpers](stdlib/option-and-result.md).

With Part II complete, you know the core language! Move on to Part III to work with text and data structures in [UTF-8 Strings and Copy-on-Write Collections](strings-and-collections.md).
