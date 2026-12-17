# Coming from Swift, Go, Ruby, or Python

Finch deliberately borrows the best ideas from several ecosystems—Swift's value types and readability, Go's colorless green threads and single-binary deployment, Ruby's expressive block-driven ergonomics, and Python's clarity and low-ceremony tooling—while cutting out the hazards that complicate concurrent applications.

If you already write **Swift**, **Go**, **Ruby**, or **Python**, jump straight to your language below to see what transfers immediately, what changes, and where to dive deeper in this book.

## At a Glance

| Dimension | Swift | Go | Ruby | Python | Finch |
| :--- | :--- | :--- | :--- | :--- | :--- |
| **Compilation & deployment** | AOT native binary | AOT single native binary | Interpreted / JIT VM | Interpreted VM | AOT single native binary (`finch build`) |
| **Memory management** | ARC + `weak` / `unowned` | Tracing GC | Tracing GC | Refcounting + cycle GC | Deterministic ARC + `weak var` (no tracing pauses) |
| **Concurrency model** | `async`/`await` + `Task` / `TaskGroup` | Colorless M:N goroutines (`go`) | Threads (GVL), Fibers, Ractors | Threads (GIL), `asyncio` (`async def`/`await`) | Colorless M:N green threads (`par let`, `withScope`) |
| **Data-race safety** | `Sendable` + `actor` + isolation | Runtime race detector (`-race`) | Runtime / Ractor isolation | GIL (or manual locking in free-threaded builds) | Compile-time `Send`, task-local classes, `sending`, value-owning `Mutex<T>`, `Service<State>` |
| **Error handling** | `throws` / `try` / `catch` (and `Result`) | Multi-return `(T, error)` + `if err != nil` | `raise` / `rescue` exceptions | `raise` / `try` / `except` exceptions | Explicit `Result<T, E>` + postfix `?` (no exceptions) |
| **Nullability** | `T?`, `if let`, `guard let`, `?.`, `??` | Pointers/interfaces can be `nil` | Any value can be `nil` | Any value can be `None` | `T?`, `if let`, `guard let`, `?.`, `??` |
| **Types & abstraction** | `struct`, `class` (inheritance), `protocol`, `enum` | `struct` (value/pointer), implicit `interface` | Dynamic classes, modules, mixins | Dynamic classes, duck typing, `Protocol` | Value `struct` + `.copy(...)`, flat `class`, explicit `trait` + `impl`, payload `enum` |
| **Tooling** | `swift build` / `test` | `go build` / `test` / `fmt` | `bundle`, `rspec`/`minitest`, `rubocop` | `uv`/`pip`, `pytest`, `ruff` | Unified `finch` (`new`, `run`, `build`, `test`, `fmt`, `lsp`) |

---

## Coming from Swift

Swift developers usually feel at home in Finch within minutes. Finch shares Swift's taste for readable call sites, value semantics, and safe optionals, while trading function coloring and `mutating` complexity for Go-style green threads and simpler ownership.

### What feels immediately familiar

- **Bindings & types:** `let` for immutable bindings, `var` for reassignment, local type inference, and explicit function signatures ([Variables, Types, and Control Flow](basics.md)).
- **Ordered argument labels & trailing closures:** Labels are part of a callable's name, `_` omits an external label, the first trailing closure is unlabeled, and subsequent trailing closures carry their labels in declaration order ([Functions, Argument Labels, and Closures](functions-and-closures.md)).
- **Copy-on-write value types:** `struct`, `String`, `Array<T>` (`[T]`), `Dictionary<K, V>` (`[K: V]`), and `Set<T>` all have value semantics backed by copy-on-write storage ([UTF-8 Strings and Copy-on-Write Collections](strings-and-collections.md)).
- **Optionals & payload enums:** `T?`, `if let`, `guard let name else` shadowing, optional chaining (`?.`), nil-coalescing (`??`), and enums with associated payloads ([Enums, Optionals, and Pattern Matching](enums-and-matching.md)).
- **ARC & weak references:** Deterministic Automatic Reference Counting for `class` instances with `weak var` for breaking reference cycles ([Structs, Synthesized `copy`, and Classes](structs-and-classes.md)).
- **Traits & testing:** `trait` with `associatedtype` mirrors Swift's `protocol`, and `@Test` / `#expect(...)` mirror Swift Testing ([Traits, Generics, and Existentials](traits-and-generics.md), [Testing, Formatting, and Editor Setup](testing-formatting-and-editors.md)).

### Key differences to know

- **No `async` / `await` function coloring.** Any ordinary function can wait on files, sockets, timers, locks, or services. Replace `async let` with `par let` and `withTaskGroup` with `withScope`—and drop `async`/`await` from every signature and call site ([Green Threads, `par let`, and Scoped Tasks](green-threads.md)).
- **Explicit `Result<T, E>` + `?` instead of `throws` / `try` / `catch`.** Finch has no `try`, `catch`, `throw`, or `throws`. Fallible functions return `Result<T, E>` (always spelling both types), propagate with postfix `?`, and parenthesize member access after propagation: `(fetchUser(id)?).name`. Reserve `?.` strictly for optionals ([Typed Errors with `Result` and `?`](error-handling.md)).
- **Immutable struct receivers and synthesized `.copy(...)` instead of `mutating func`.** Struct methods never mutate `self` in place; instead they return a replacement value, and the compiler synthesizes `.copy(...)` alongside memberwise initialization ([Structs, Synthesized `copy`, and Classes](structs-and-classes.md#memberwise-construction-and-synthesized-copy)).
- **Exhaustive `match` instead of `switch`.** Pattern matching uses `match expr { case ... => ... }` expressions with no implicit fallthrough ([Enums, Optionals, and Pattern Matching](enums-and-matching.md#exhaustive-match-expressions)).
- **Explicit `impl Trait for Type` and header synthesis.** Implement traits in `impl Trait for Type { ... }` blocks rather than `extension`s. Request compiler synthesis directly on a struct or enum header (`struct Point: Equatable, Debug, Encode, Decode`), and omit a trait from the list when writing a custom `impl` ([Traits, Generics, and Existentials](traits-and-generics.md#compiler-synthesized-conformances)).
- **Flat classes and `Service<State>` instead of inheritance and `actor`.** Classes have identity and no inheritance, stay strictly task-local (never `Send`), and have no `weak` closure captures. Use [`Service<State>`](actors-locks-and-cleanup.md#actors-with-servicestate) inside `withScope` for structured actors, and [`scoped { ... } onExit: { ... }`](actors-locks-and-cleanup.md#scoped-cleanup-with-scoped--onexit) instead of `defer`.
- **Directory-as-module visibility.** A directory is a module, declarations are module-private by default, and `pub` exports public APIs ([Modules, Packages, and Workspaces](modules-and-workspaces.md)).

### Swift vs. Finch

**Swift:**

```swift
struct Profile: Codable, Equatable {
    var name: String
    var retries: Int

    mutating func bumpRetries() {
        retries += 1
    }
}

func loadSummary(id: Int) async throws -> String {
    async let profile = fetchProfile(id: id)
    async let count = fetchOrderCount(id: id)
    let p = try await profile
    let c = try await count
    return "\(p.name): \(c) orders"
}
```

**Finch:**

```finch
struct Profile: Equatable, Encode, Decode {
    let name: String
    let retries: Int
}

impl Profile {
    func bumpingRetries() -> Profile {
        self.copy(retries: self.retries + 1)
    }
}

# enum AppError { case failed(String) }
# func fetchProfile(id: Int) -> Result<Profile, AppError> { .ok(Profile(name: "Ada", retries: 0)) }
# func fetchOrderCount(id: Int) -> Result<Int, AppError> { .ok(3) }
func loadSummary(id: Int) -> Result<String, AppError> {
    par let profile = fetchProfile(id: id)?
    par let count = fetchOrderCount(id: id)?
    return .ok("\(profile.name): \(count) orders")
}
```

Notice how `loadSummary` stays a plain synchronous-looking function—no `async`, `await`, `try`, or `throws`—while still running `fetchProfile` and `fetchOrderCount` concurrently and cancelling the sibling immediately if either returns `.err`.

---

## Coming from Go

Go developers appreciate how easy it is to spin up concurrent network services and ship a single native binary. Finch keeps that exact M:N green-thread execution model and single-binary workflow, while eliminating goroutine leaks, data races, nil pointer panics, and repetitive `if err != nil` boilerplate at compile time.

### What feels immediately familiar

- **Colorless M:N green threads.** Ordinary functions suspend transparently on I/O, timers, and locks across a pool of OS threads—there is no `async`/`await` split anywhere in the language or standard library ([Green Threads, `par let`, and Scoped Tasks](green-threads.md)).
- **Single native executable.** `finch build` compiles ahead of time to a self-contained native binary with no external runtime VM.
- **Directory-as-module packages.** Every directory of `.finch` files forms one module, and exported APIs are explicitly marked (`pub` instead of capitalized identifiers) ([Modules, Packages, and Workspaces](modules-and-workspaces.md)).
- **Errors as ordinary values.** Failures are returned and inspected as values rather than thrown across call stacks ([Typed Errors with `Result` and `?`](error-handling.md)).
- **Batteries-included CLI.** `finch build`, `finch run`, `finch test`, and `finch fmt` mirror the day-to-day simplicity of `go build`, `go run`, `go test`, and `go fmt` ([Testing, Formatting, and Editor Setup](testing-formatting-and-editors.md)).

### Key differences and upgrades

- **Structured concurrency instead of detached `go`, `WaitGroup`, and `errgroup`.** Finch has no detached background goroutines. Fixed concurrency uses `par let`, and dynamic child tasks live inside `withScope { scope in scope.spawn { ... } }`. When one `par let` branch fails with `?`, sibling tasks are cancelled and drained automatically before the function returns—no manual `context.Context` plumbing on every signature ([Green Threads, `par let`, and Scoped Tasks](green-threads.md)).
- **Compile-time data-race freedom instead of `-race`.** The compiler derives `Send` automatically, keeps mutable `class` instances confined to one task, and enforces exclusive ownership transfers via `sending` ([Task Isolation and `sending` Transfers](isolation-and-sending.md)).
- **Value-owning `Mutex<T>`, `sync.withLocks`, `Service<State>`, and pull `Stream<T>` instead of bare mutexes and user channels.** A Finch `Mutex<T>` owns its protected value so callers cannot forget to lock it; `sync.withLocks` acquires 2–10 mutexes in canonical order to prevent deadlocks; `Service<State>` replaces goroutine-owned select loops; and lazy pull `Stream<T>` with `streams.merge`, `.buffer(capacity:)`, and `.latest()` replaces manual channel plumbing ([Scoped Cleanup, Actors (`Service`), Mutexes, and Streams](actors-locks-and-cleanup.md)).
- **Sum types, `T?`, and `Result<T, E>` + `?` instead of `nil` panics and `if err != nil`.** There are no nil pointer dereferences on non-optional types and no ambiguous zero values. Pattern matching with `match` is checked for exhaustiveness at compile time ([Enums, Optionals, and Pattern Matching](enums-and-matching.md), [Typed Errors with `Result` and `?`](error-handling.md)).
- **Explicit `impl Trait for Type` instead of implicit interfaces.** Types opt into traits explicitly (or via header synthesis like `: Equatable, Encode, Decode`), so conformances never break silently ([Traits, Generics, and Existentials](traits-and-generics.md)).
- **Deterministic ARC and lexical `scoped` instead of GC and function-scoped `defer`.** Memory is reclaimed deterministically without stop-the-world GC pauses, and `scoped { ... } onExit: { ... }` runs cleanup at the exact block boundary (safe inside loops!) rather than waiting until the enclosing function returns ([Scoped Cleanup, Actors (`Service`), Mutexes, and Streams](actors-locks-and-cleanup.md#scoped-cleanup-with-scoped--onexit)).

### Go vs. Finch

**Go:**

```go
func fetchBoth(ctx context.Context, id int) (Report, error) {
    g, ctx := errgroup.WithContext(ctx)
    var user User
    var stats Stats

    g.Go(func() error {
        var err error
        user, err = getUser(ctx, id)
        return err
    })
    g.Go(func() error {
        var err error
        stats, err = getStats(ctx, id)
        return err
    })
    if err := g.Wait(); err != nil {
        return Report{}, err
    }
    return Report{User: user, Stats: stats}, nil
}
```

**Finch:**

```finch
# struct User { let name: String }
# struct Stats { let visits: Int }
# struct Report { let user: User; let stats: Stats }
# enum AppError { case unavailable }
# func getUser(_ id: Int) -> Result<User, AppError> { .ok(User(name: "Ada")) }
# func getStats(_ id: Int) -> Result<Stats, AppError> { .ok(Stats(visits: id)) }
func fetchBoth(_ id: Int) -> Result<Report, AppError> {
    par let user = getUser(id)?
    par let stats = getStats(id)?
    return .ok(Report(user: user, stats: stats))
}
```

Both branches run concurrently on green threads, either failure cancels and drains the sibling immediately, and there is no shared mutable `var` across goroutines to guard or forget.

---

## Coming from Ruby

Ruby developers love code that reads cleanly from left to right—expressive blocks, named keyword arguments, and APIs that get out of your way. Finch preserves that human-friendly feel while compiling to fast native code with static types and true multi-core parallelism.

### What feels immediately familiar

- **Block-oriented APIs via trailing closures.** Expressions like `withScope { scope in ... }`, `scoped { ... } onExit: { ... }`, `items.filter { x in x > 0 }`, and `items.map { x in x * 2 }` bring the same clean flow as Ruby's `do |x| ... end` blocks ([Functions, Argument Labels, and Closures](functions-and-closures.md#closures)).
- **Readable keyword-style calls.** Ordered argument labels like `padLeft("42", toLength: 5, with: "0")` and `user.copy(role: "admin")` make call sites self-documenting without looking up positional parameter order.
- **String interpolation and grapheme-aware strings.** `"Hello, \(user.name)!"` works like `"Hello, #{user.name}!"`, and iterating a `String` yields extended grapheme clusters by default so emoji and accented characters are never split accidentally ([UTF-8 Strings and Copy-on-Write Collections](strings-and-collections.md#utf-8-strings)).
- **Friendly integrated tooling.** `finch new`, `finch test` (`@Test` / `#expect`), and `finch fmt` keep project workflows cohesive out of the box ([Testing, Formatting, and Editor Setup](testing-formatting-and-editors.md)).

### Key differences and shifts

- **Static types with local inference (no `NoMethodError` at runtime).** Function parameters and return types are written explicitly, while local `let`/`var` bindings are inferred. Instead of reopening classes or monkey-patching, Finch uses explicit `trait`s and one-field wrapper `struct`s ([Traits, Generics, and Existentials](traits-and-generics.md#coherence-one-field-wrappers-and-typealias)).
- **True multi-core parallelism with no GVL.** Finch schedules thousands of green threads across all CPU cores simultaneously, and the compiler verifies thread safety before your program runs ([Green Threads, `par let`, and Scoped Tasks](green-threads.md), [Task Isolation and `sending` Transfers](isolation-and-sending.md)).
- **Immutable value types by default.** In Ruby, arrays, hashes, and objects are mutable references—mutating a passed array changes the caller's array unless you remember `.dup`. In Finch, `struct`, `String`, `Array`, `Map`, and `Set` are copy-on-write value types whose methods return replacements (`items.appending(x)`, `order.copy(status: .shipped)`). Reserve `class` for resources or entities with genuine identity ([Structs, Synthesized `copy`, and Classes](structs-and-classes.md)).
- **Explicit `T?` and `Result<T, E>` instead of pervasive `nil` and `raise`/`rescue`.** Values cannot silently be `nil` unless typed as `T?`, and recoverable failures are explicit `Result<T, E>` return values propagated with `?` instead of exceptions ([Enums, Optionals, and Pattern Matching](enums-and-matching.md), [Typed Errors with `Result` and `?`](error-handling.md)).

### Ruby vs. Finch

**Ruby:**

```ruby
def load_active_emails(path)
  File.open(path) do |file|
    file.readlines
      .map(&:strip)
      .reject(&:empty?)
      .map { |line| parse_user(line) }
      .select(&:active?)
      .map(&:email)
  end
end
```

**Finch:**

```finch,no_run
import io

# struct User { let email: String; let isActive: Bool }
# func parseUser(_ line: String) -> User? { .some(User(email: line, isActive: true)) }
func loadActiveEmails(_ path: String) -> Result<[String], IOError> {
    io.withFile(path, body: { file in
        let raw = file.readAll()?
        let emails = raw.lines()
            .map { line in line.trimmed() }
            .filter { line in !line.isEmpty }
            .compactMap { line in parseUser(line) }
            .filter { user in user.isActive }
            .map { user in user.email }
        return .ok(emails)
    })
}
```

The block-driven resource management (`io.withFile`) and transformation pipeline read just as fluently as Ruby, while type-checking every step, closing the file deterministically on every exit path, and compiling directly to native machine code.

---

## Coming from Python

Python developers value clear, readable code with minimal syntax noise, convenient collections, and fast iteration. Finch gives you a similarly clean surface—plus strict typed JSON codecs built into the compiler—while removing the GIL, the `async`/`await` ecosystem split, runtime `None`/`TypeError` surprises, and virtual-environment deployment headaches.

### What feels immediately familiar

- **Low-ceremony syntax without semicolons.** `for item in items`, `while`, `if`, string interpolation `"\(x)"` (just like Python f-strings `f"{x}"`), and concise literals for `[T]`, `[K: V]`, and `Set.from([...])` ([Variables, Types, and Control Flow](basics.md), [UTF-8 Strings and Copy-on-Write Collections](strings-and-collections.md)).
- **Typed records and strict JSON decoding.** Declaring `struct Config: Equatable, Debug, Encode, Decode` gives you default field values, structural equality, debug formatting, and strict JSON encoding/decoding—similar to `@dataclass` + Pydantic, but checked completely at compile time with zero runtime reflection overhead ([JSON Codecs and Importing Rust Crates](json-and-rust-interop.md)).
- **Modern manifest-driven workflow.** `finch.toml` and `finch` (`new`, `check`, `run`, `test`, `fmt`) play the same unified role as `pyproject.toml` paired with `uv`, `pytest`, and `ruff` ([Installing & Your First Finch Project](getting-started.md)).
- **Calling Rust crates when you need native libraries.** Just as Python projects wrap Rust libraries via PyO3, Finch packages can import Rust crates directly through `[rust.<module>]` in `finch.toml` with generated typed bindings ([JSON Codecs and Importing Rust Crates](json-and-rust-interop.md#importing-rust-crates-via-finchtoml)).

### Key differences and shifts

- **No GIL and no `async def` / `await` split.** In Python, mixing blocking libraries with `asyncio` requires thread-pool wrappers or separate async drivers. In Finch, every standard library I/O call (`io.File`, `io.Socket`, `io.Listener`, `tasks.sleep`) suspends only its lightweight green thread while utilizing all CPU cores—no colored functions required ([Green Threads, `par let`, and Scoped Tasks](green-threads.md)).
- **Braces, static types, `T?`, and `Result<T, E>` instead of indentation, `None`, and `try`/`except`.** Blocks are delimited with `{ ... }`, types are checked ahead of time, optional values must be unwrapped (`if let`, `guard let`, `??`), and recoverable errors flow through `Result<T, E>` and `?` ([Enums, Optionals, and Pattern Matching](enums-and-matching.md), [Typed Errors with `Result` and `?`](error-handling.md)).
- **No accidental shared-list/dict mutation bugs.** Python lists and dicts are mutable references (a classic source of aliased-argument and default-argument bugs). Finch's `Array`, `Map`, `Set`, and `struct` are copy-on-write value types, so passing a collection to a helper or spawning a concurrent task can never silently mutate your local copy ([UTF-8 Strings and Copy-on-Write Collections](strings-and-collections.md), [Task Isolation and `sending` Transfers](isolation-and-sending.md)).
- **Single-binary deployment.** Instead of shipping an interpreter, virtualenv, and wheels, `finch build` emits a standalone native executable.

### Python vs. Finch

**Python:**

```python
import asyncio
from dataclasses import dataclass

@dataclass(frozen=True)
class ServiceConfig:
    host: str
    port: int = 8080

async def check_endpoints(urls: list[str]) -> list[int]:
    async with asyncio.TaskGroup() as tg:
        tasks = [tg.create_task(fetch_status(u)) for u in urls]
    return [t.result() for t in tasks]
```

**Finch:**

```finch
import Json
import tasks

struct ServiceConfig: Equatable, Debug, Encode, Decode {
    let host: String
    let port: Int = 8080
}

func loadConfig(_ raw: String) -> Result<ServiceConfig, JsonError> {
    Json.decode(raw)
}

# enum FetchError { case unreachable }
# func fetchStatus(_ url: String) -> Result<Int, FetchError> { .ok(200) }
func checkEndpoints(_ urls: [String]) -> Result<[Int], FetchError> {
    tasks.parMapFallible(urls, limit: 8, transform: { url in
        fetchStatus(url)
    })
}
```

`ServiceConfig` automatically synthesizes strict `Json.encode`/`Json.decode` (accepting omitted `"port"` because it has a default, and rejecting unknown or duplicate keys), while `tasks.parMapFallible` bounds concurrency to 8 green threads and cancels remaining work on the first error—without `async def`, `await`, or an event-loop runner.

---

## Where to go next

Ready to learn Finch's core building blocks in order? Continue to Part II starting with [Variables, Types, and Control Flow](basics.md), or jump straight to the chapters most relevant to your background:

- **Value types, `.copy(...)`, and ARC:** [Structs, Synthesized `copy`, and Classes](structs-and-classes.md)
- **Errors and pattern matching:** [Enums, Optionals, and Pattern Matching](enums-and-matching.md) and [Typed Errors with `Result` and `?`](error-handling.md)
- **Concurrency and isolation:** [Green Threads, `par let`, and Scoped Tasks](green-threads.md), [Task Isolation and `sending` Transfers](isolation-and-sending.md), and [Scoped Cleanup, Actors (`Service`), Mutexes, and Streams](actors-locks-and-cleanup.md)
- **Complete API lookup:** [Standard Library Overview](stdlib/intro.md)
