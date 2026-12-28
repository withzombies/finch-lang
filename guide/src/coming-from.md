# Coming from Swift, Go, Ruby, or Python

Finch deliberately borrows the best ideas from several ecosystems—Swift's value types and readability, Go's colorless green threads and single-binary deployment, Ruby's expressive block-driven ergonomics, and Python's clarity and low-ceremony tooling—while cutting out the hazards that complicate concurrent applications.

If you already write **Swift**, **Go**, **Ruby**, or **Python**, jump straight to your language below to see what transfers immediately, what changes, and where to dive deeper in this book.

## At a Glance

| Dimension | Swift | Go | Ruby | Python | Finch |
| :--- | :--- | :--- | :--- | :--- | :--- |
| **Compilation & deployment** | AOT native binary | AOT single native binary | Interpreted / JIT VM | Interpreted VM | AOT single native binary (`finch build`) |
| **Memory management** | ARC + `weak` / `unowned` | Tracing GC | Tracing GC | Refcounting + cycle GC | Deterministic ARC + `weak var` (no tracing pauses) |
| **Concurrency model** | `async`/`await` + `Task` / `TaskGroup` | Colorless M:N goroutines (`go`) | Threads (GVL), Fibers, Ractors | Threads (GIL), `asyncio` (`async def`/`await`) | Colorless M:N green threads (`par let`, `withScope`, `tasks.withPool`, `streams.worklist`, `.tryParMap`) |
| **Data-race safety** | `Sendable` + `actor` + isolation | Runtime race detector (`-race`) | Runtime / Ractor isolation | GIL (or manual locking in free-threaded builds) | Compile-time `Send`, actors, `move`, value-owning `Mutex<T>`, `Service<State>` |
| **Error handling** | `throws` / `try` / `catch` (and `Result`) | Multi-return `(T, error)` + `if err != nil` | `raise` / `rescue` exceptions | `raise` / `try` / `except` exceptions | Explicit `Result<T, E>` + postfix `?` (no exceptions) |
| **Nullability** | `T?`, `if let`, `guard let`, `?.`, `??` | Pointers/interfaces can be `nil` | Any value can be `nil` | Any value can be `None` | `T?`, `if let`, `guard let`, `?.`, `??` |
| **Types & abstraction** | `struct`, `class` (inheritance), `protocol`, `enum` | `struct` (value/pointer), implicit `interface` | Dynamic classes, modules, mixins | Dynamic classes, duck typing, `Protocol` | Value `struct` + `.copy(...)`, flat `class`, explicit `trait` + `impl`, payload `enum` |
| **Tooling** | `swift build` / `test` | `go build` / `test` / `fmt` | `bundle`, `rspec`/`minitest`, `rubocop` | `uv`/`pip`, `pytest`, `ruff` | Unified `finch` (`new`, `run`, `build`, `test`, `fmt`, `lint`, `lsp`) |

---

## Coming from Swift

Swift developers usually feel at home in Finch within minutes. Finch shares Swift's taste for readable call sites, value semantics, and safe optionals, while trading function coloring and `mutating` complexity for Go-style green threads and simpler ownership.

### What feels immediately familiar

- **Bindings & types:** `let` for immutable bindings, `var` for reassignment, local type inference, and explicit function signatures ([Variables, Types, and Control Flow](basics.md)).
- **Ordered argument labels & trailing closures:** Labels are part of a callable's name, `_` omits an external label, the first trailing closure is unlabeled, and subsequent trailing closures carry their labels in declaration order ([Functions, Argument Labels, and Closures](functions-and-closures.md)).
- **Copy-on-write value types:** `struct`, `String`, `Array<T>` (`[T]`), `Dictionary<K, V>` (`[K: V]`), and `Set<T>` all have value semantics backed by copy-on-write storage ([UTF-8 Strings and Copy-on-Write Collections](strings-and-collections.md)).
- **Optionals & payload enums:** `T?`, `if let`, `guard let name else` shadowing, optional chaining (`?.`), nil-coalescing (`??`), and enums with associated payloads ([Enums, Optionals, and Pattern Matching](enums-and-matching.md)).
- **ARC & weak references:** Deterministic Automatic Reference Counting for `class` instances with `weak var` for breaking reference cycles ([Structs, Synthesized `copy`, and Classes](structs-and-classes.md)).
- **Traits & testing:** `trait` with `associatedtype` mirrors Swift's `protocol`, and `@Test`, `#expect(...)` and `#require(...)` mirror Swift Testing. `#require` needs no `try` ([Traits, Generics, and Existentials](traits-and-generics.md), [Testing, Formatting, and Editor Setup](testing-formatting-and-editors.md)).

### Key differences to know

- **No `async` / `await` function coloring.** Any ordinary function can wait on files, sockets, timers, locks, or services. Replace `async let` with `par let` and `withTaskGroup` with `withScope`—and drop `async`/`await` from every signature and call site ([Green Threads, `par let`, and Scoped Tasks](green-threads.md)).
- **Explicit `Result<T, E>` + `?` instead of `throws` / `try` / `catch`.** Finch has no `try`, `catch`, `throw`, or `throws`. Fallible functions return `Result<T, E>` (always spelling both types), propagate with postfix `?`, and parenthesize member access after propagation: `(fetchUser(id)?).name`. Reserve `?.` strictly for optionals ([Typed Errors with `Result` and `?`](error-handling.md)).
- **Immutable struct receivers and synthesized `.copy(...)` instead of `mutating func`.** Struct methods never mutate `self` in place; instead they return a replacement value, and the compiler synthesizes `.copy(...)` alongside memberwise initialization ([Structs, Synthesized `copy`, and Classes](structs-and-classes.md#memberwise-construction-and-synthesized-copy)).
- **f-strings instead of `\(value)`.** Write `f"Hello, {name}"`. The [example below](#swift-string-interpolation) shows the error for the Swift form ([Using `print` and f-strings](printing-and-formatting.md)).
- **Explicit `.some(value)`.** Finch does not wrap a value where `T?` is expected. Write `return .some(n)`, or let `finch lint --fix` add it. `x == 3` is an error for an `Int?`. Unwrap first, as in `if let x, x == 3` ([Writing `.some`](enums-and-matching.md#writing-some)).
- **Exhaustive `match` instead of `switch`.** Pattern matching uses `match expr { case ... => ... }` expressions with no implicit fallthrough ([Enums, Optionals, and Pattern Matching](enums-and-matching.md#exhaustive-match-expressions)).
- **Explicit `impl Trait for Type` and header synthesis.** Implement traits in `impl Trait for Type { ... }` blocks rather than `extension`s. Request compiler synthesis directly on a struct or enum header (`struct Point: Equatable, Debug, Encode, Decode`), and omit a trait from the list when writing a custom `impl` ([Traits, Generics, and Existentials](traits-and-generics.md#compiler-synthesized-conformances)).
- **Classes and actors have identity and no inheritance.** Share a class with fixed, shareable fields. A mutable class can change owners with `move`. An [actor](actors-locks-and-cleanup.md#one-turn-per-actor) serializes its methods even across a wait. Use [`Service<State>`](actors-locks-and-cleanup.md#actors-with-servicestate) for a scoped owner.
- **Directory-as-module visibility.** A directory is a module, declarations are module-private by default, and `pub` exports public APIs ([Modules, Packages, and Workspaces](modules-and-workspaces.md)).

- **Constants of a type.** `static let` stands in an `impl` and holds a value that the compiler can work out, so it never runs code at the first read. There is no `static var`. A leading dot selects only enum cases, so write `Theme.usual` ([Constants of a type](structs-and-classes.md#constants-of-a-type-with-static-let)).
- **Defaults of associated values** work as in Swift: `case line(width: Int = 1)` is made with `.line()`. A pattern names every value ([Defaults for payload values](enums-and-matching.md#defaults-for-payload-values)).

### Swift vs. Finch

<div class="listing-label"><strong>Swift</strong></div>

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

<div class="listing-label"><strong>Finch</strong></div>

```finch
import json

struct Profile: Equatable, Encode, Decode {
    let name: String
    let tags: [String]
    let retries: Int = 0
}

impl Profile {
    func bumpingRetries() -> Profile {
        self.copy(retries: self.retries + 1)
    }
}

# enum AppError: Equatable { case failed(String) }
# func fetchProfile(id: Int) -> Result<Profile, AppError> { .ok(Profile(name: "Ada", tags: ["core"])) }
# func fetchOrderCount(id: Int) -> Result<Int, AppError> { .ok(3) }
func loadSummary(id: Int) -> Result<String, AppError> {
    par let profile = fetchProfile(id: id)?
    par let count = fetchOrderCount(id: id)?
    return .ok(f"{profile.name}: {count} orders")
}
# func main() {
#     let p = Profile(name: "Ada", tags: ["core"]).bumpingRetries()
#     if let encoded = json.encode(p).ok() {
#         let decoded: Result<Profile, JsonError> = json.decode(encoded)
#         assert(decoded == .ok(p))
#     }
#     assert(loadSummary(id: 1) == .ok("Ada: 3 orders"))
# }
```

Notice how `loadSummary` stays a plain synchronous-looking function—no `async`, `await`, `try`, or `throws`—while still running `fetchProfile` and `fetchOrderCount` concurrently and cancelling the sibling immediately if either returns `.err`.

### Swift string interpolation

A string needs the prefix `f`, and a value goes in braces.

| Swift | Finch |
| --- | --- |
| `"Hello, \(name)"` | `f"Hello, {name}"` |
| `"{\"id\": \(id)}"` | `f"{{\"id\": {id}}}"` |
| `String(format: "%.2f", cost)` | `f"{cost:.2f}"` |
| `"\(nickname ?? "none")"` | `f"{nickname ?? "none"}"` |
| `"\(items)"` | `f"{items!r}"` |

**Reject** the Swift form. The help shows the string to write.

```finch,compile_fail
func main() {
    let name = "Wren"
    print("Hello, \(name)")
}
```

```text
error[E0014]: `\(` does not insert a value
 --> main.finch:3:19
  |
3 |     print("Hello, \(name)")
  |                   ^^^^^^^ use an f-string
  |
  = help: write `f"Hello, {name}"`
```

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
- **Compile-time data-race freedom instead of `-race`.** The compiler derives `Send` automatically, keeps mutable `class` instances confined to one task, and enforces exclusive ownership transfers via `sending` ([Task isolation and `move`](isolation-and-sending.md)).
- **Value-owning `Mutex<T>`, `sync.withLocks`, `Service<State>`, and pull `Stream<T>` instead of bare mutexes and user channels.** A Finch `Mutex<T>` owns its protected value so callers cannot forget to lock it; `sync.withLocks` acquires 2–10 mutexes in canonical order to prevent deadlocks; `Service<State>` replaces goroutine-owned select loops; and lazy pull `Stream<T>` with `streams.merge`, `.buffer(capacity:)`, and `.latest()` replaces manual channel plumbing ([Scoped cleanup, actors, mutexes, and streams](actors-locks-and-cleanup.md)).
- **Sum types, `T?`, and `Result<T, E>` + `?` instead of `nil` panics and `if err != nil`.** There are no nil pointer dereferences on non-optional types and no ambiguous zero values. Pattern matching with `match` is checked for exhaustiveness at compile time ([Enums, Optionals, and Pattern Matching](enums-and-matching.md), [Typed Errors with `Result` and `?`](error-handling.md)).
- **Explicit `impl Trait for Type` instead of implicit interfaces.** Types opt into traits explicitly (or via header synthesis like `: Equatable, Encode, Decode`), so conformances never break silently ([Traits, Generics, and Existentials](traits-and-generics.md)).
- **Resource lifetime.** A file closes when its last owner releases it. For a fixed endpoint, call `io.withFile(path) { file in … }` or `socket.use { peer in … }`. Write [`scoped`](actors-locks-and-cleanup.md#scoped-cleanup-with-scoped--onexit) when you need your own cleanup action.

### Go vs. Finch

<div class="listing-label"><strong>Go</strong></div>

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

<div class="listing-label"><strong>Finch</strong></div>

```finch
import streams
import sync
import tasks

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

func countReachable(_ seeds: [String]) -> Int {
    let visits = sync.ConcurrentMap<String, Int>.new()
    return tasks.withPool(limit: 4) {
        streams.worklist(seeds: seeds, dedupBy: { u in u }) { url, _ in
            _ = visits.upsert(url, default: { 1 }, update: { n in n + 1 })
            return url
        }
            .toArray()
            .count
    }
}
# func main() {
#     assert(fetchBoth(7).isOk)
#     assert(countReachable(["/a", "/b", "/a"]) == 2)
# }
```

In `fetchBoth`, both branches run concurrently on green threads, either failure cancels and drains the sibling immediately, and there is no shared mutable `var` across goroutines to guard or forget. For dynamic worker pools and fan-out/fan-in pipelines (replacing Go's channels, `sync.WaitGroup`, and `sync.Map`), `countReachable` composes `tasks.withPool`, `streams.worklist`, and a sharded `sync.ConcurrentMap` with `<K, V>` supplied directly on the right-hand side so the `let` binding is inferred.

---

## Coming from Ruby

Ruby developers love code that reads cleanly from left to right—expressive blocks, named keyword arguments, and APIs that get out of your way. Finch preserves that human-friendly feel while compiling to fast native code with static types and true multi-core parallelism.

### What feels immediately familiar

- **Block-oriented APIs via trailing closures.** Expressions like `withScope { scope in ... }`, `io.withFile(path) { file in ... }`, `items.filter { x in x > 0 }`, and `items.map { x in x * 2 }` bring the same clean flow as Ruby's `do |x| ... end` blocks ([Functions, Argument Labels, and Closures](functions-and-closures.md#closures)).
- **Readable keyword-style calls.** Ordered argument labels like `padLeft("42", toLength: 5, with: "0")` and `user.copy(role: "admin")` make call sites self-documenting without looking up positional parameter order.
- **String interpolation and grapheme-aware strings.** `f"Hello, {user.name}!"` works like `"Hello, #{user.name}!"`, and iterating a `String` yields extended grapheme clusters by default so emoji and accented characters are never split accidentally ([UTF-8 Strings and Copy-on-Write Collections](strings-and-collections.md#utf-8-strings)).
- **Friendly integrated tooling.** `finch new`, `finch test` (`@Test` / `#expect`), and `finch fmt` keep project workflows cohesive out of the box ([Testing, Formatting, and Editor Setup](testing-formatting-and-editors.md)).

### Key differences and shifts

- **Static types with local inference (no `NoMethodError` at runtime).** Function parameters and return types are written explicitly, while local `let`/`var` bindings are inferred. Instead of reopening classes or monkey-patching, Finch uses explicit `trait`s and one-field wrapper `struct`s ([Traits, Generics, and Existentials](traits-and-generics.md#coherence-one-field-wrappers-and-typealias)).
- **True multi-core parallelism with no GVL.** Finch schedules thousands of green threads across all CPU cores simultaneously, and the compiler verifies thread safety before your program runs ([Green Threads, `par let`, and Scoped Tasks](green-threads.md), [Task isolation and `move`](isolation-and-sending.md)).
- **Immutable value types by default.** In Ruby, arrays, hashes, and objects are mutable references—mutating a passed array changes the caller's array unless you remember `.dup`. In Finch, `struct`, `String`, `Array`, `Map`, and `Set` are copy-on-write value types whose methods return replacements (`items.appending(x)`, `order.copy(status: .shipped)`). Reserve `class` for resources or entities with genuine identity ([Structs, Synthesized `copy`, and Classes](structs-and-classes.md)).
- **Explicit `T?` and `Result<T, E>` instead of pervasive `nil` and `raise`/`rescue`.** Values cannot silently be `nil` unless typed as `T?`, and recoverable failures are explicit `Result<T, E>` return values propagated with `?` instead of exceptions ([Enums, Optionals, and Pattern Matching](enums-and-matching.md), [Typed Errors with `Result` and `?`](error-handling.md)).

### Ruby vs. Finch

<div class="listing-label"><strong>Ruby</strong></div>

```ruby
require "uri"

def format_active_hosts(raw_urls)
  raw_urls
    .map(&:strip)
    .reject(&:empty?)
    .filter_map { |line| URI.parse(line) rescue nil }
    .select { |u| u.is_a?(URI::HTTP) && u.host }
    .map { |u| u.host.downcase }
    .join(", ")
end
```

<div class="listing-label"><strong>Finch</strong></div>

```finch
import cli
import fmt
import uri

func formatActiveHosts(_ rawUrls: [String]) -> String {
    let hosts = rawUrls
        .map { line in line.trimmed() }
        .filter { line in !line.isEmpty }
        .compactMap { line in uri.parse(line).ok() }
        .filter { parsed in parsed.isHttp() }
        .map { parsed in parsed.host }
    return fmt.joinMapped(hosts, separator: ", ") { host in host.lowercased() }
}
# func main() {
#     let cmd = cli.Command.new("hosts")
#         .flag(cli.Flag.bool("unique", short: "u", help: "Deduplicate hosts"))
#     assert(cmd.parseArgs(["-u"]).isOk)
#     let out = formatActiveHosts(["  https://Finch.dev/docs ", "", "mailto:a@b", "http://example.com"])
#     assert(out == "finch.dev, example.com")
# }
```

Fluent method chains, `Result.ok()` for bridging fallible `uri.parse` into `compactMap`, `fmt.joinMapped`, and declarative `cli.Command` read just as cleanly as Ruby (and `io.withFile` / `scoped` handle block-driven resource cleanup deterministically), while type-checking every step and compiling directly to native machine code.

---

## Coming from Python

Python developers value clear, readable code with minimal syntax noise, convenient collections, and fast iteration. Finch gives you a similarly clean surface—plus strict typed JSON codecs built into the compiler—while removing the GIL, the `async`/`await` ecosystem split, runtime `None`/`TypeError` surprises, and virtual-environment deployment headaches.

### What feels immediately familiar

- **Low-ceremony syntax without semicolons.** `for item in items`, `while`, `if`, f-strings such as `f"{x}"` and `f"{cost:.2f}"`, and concise literals for `[T]`, `[K: V]`, and `#{...}` for a `Set` ([Variables, Types, and Control Flow](basics.md), [UTF-8 Strings and Copy-on-Write Collections](strings-and-collections.md)).
- **Typed records and strict JSON decoding.** Declaring `struct Config: Equatable, Debug, Encode, Decode` gives you default field values, structural equality, debug formatting, and strict JSON encoding/decoding—similar to `@dataclass` + Pydantic, but checked completely at compile time with zero runtime reflection overhead ([JSON codecs](json-and-rust-interop.md)).
- **Modern manifest-driven workflow.** `finch.toml` and `finch` (`new`, `check`, `run`, `test`, `fmt`) play the same unified role as `pyproject.toml` paired with `uv`, `pytest`, and `ruff` ([Installing & Your First Finch Project](getting-started.md)).
- **Calling Rust crates when you need native libraries.** Just as Python projects wrap Rust libraries via PyO3, Finch packages can import Rust crates directly through `[rust.<module>]` in `finch.toml` with generated typed bindings ([Rust interop](rust-interop.md)).

### Key differences and shifts

- **No GIL and no `async def` / `await` split.** In Python, mixing blocking libraries with `asyncio` requires thread-pool wrappers or separate async drivers. In Finch, every standard library I/O call (`io.File`, `io.Socket`, `io.Listener`, `tasks.sleep`) suspends only its lightweight green thread while utilizing all CPU cores—no colored functions required ([Green Threads, `par let`, and Scoped Tasks](green-threads.md)).
- **Braces, static types, `T?`, and `Result<T, E>` instead of indentation, `None`, and `try`/`except`.** Blocks are delimited with `{ ... }`, types are checked ahead of time, optional values must be unwrapped (`if let`, `guard let`, `??`), and recoverable errors flow through `Result<T, E>` and `?` ([Enums, Optionals, and Pattern Matching](enums-and-matching.md), [Typed Errors with `Result` and `?`](error-handling.md)).
- **No accidental shared-list/dict mutation bugs.** Python lists and dicts are mutable references (a classic source of aliased-argument and default-argument bugs). Finch's `Array`, `Map`, `Set`, and `struct` are copy-on-write value types, so passing a collection to a helper or spawning a concurrent task can never silently mutate your local copy ([UTF-8 Strings and Copy-on-Write Collections](strings-and-collections.md), [Task isolation and `move`](isolation-and-sending.md)).
- **Single-binary deployment.** Instead of shipping an interpreter, virtualenv, and wheels, `finch build` emits a standalone native executable.

### Python vs. Finch

<div class="listing-label"><strong>Python</strong></div>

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

<div class="listing-label"><strong>Finch</strong></div>

```finch
import json
import tasks

struct ServiceConfig: Equatable, Debug, Encode, Decode {
    let host: String
    let port: Int = 8080
    let tags: [String]
    let weights: [String: Float64]
}

func loadConfig(_ raw: String) -> Result<ServiceConfig, JsonError> {
    json.decode(raw)
}

# func fetchStatus(_ url: String) -> Result<Int, String> { .ok(200) }
func checkEndpoints(_ urls: [String]) -> [Result<Int, String>] {
    tasks.withPool(limit: 8) {
        urls.stream()
            .map { url in fetchStatus(url) }
            .tryParMap { status -> Result<Int, String> in
                if status >= 500 {
                    return .err(f"server error: {status}")
                }
                return .ok(status)
            }
            .toArray()
    }
}
# func main() {
#     let cfg = ServiceConfig(host: "api.local", tags: ["v1"], weights: ["a": 0.5])
#     if let text = json.encode(cfg).ok() {
#         assert(loadConfig(text) == .ok(cfg))
#     }
#     assert(checkEndpoints(["https://a.test", "https://b.test"]).count == 2)
# }
```

`ServiceConfig` automatically synthesizes strict `json.encode`/`json.decode` — including `[T]`, `[String: V]`, and `Float64` fields (accepting omitted `"port"` because it has a default, and rejecting unknown or duplicate keys) — while `tasks.withPool` + `.stream().tryParMap` runs concurrent stages under a shared 8-worker limit and forwards upstream `.err` values untouched, without `async def`, `await`, or an event-loop runner.

---

## Where to go next

Ready to learn Finch's core building blocks in order? Continue to Part II starting with [Variables, Types, and Control Flow](basics.md), or jump straight to the chapters most relevant to your background:

- **Value types, `.copy(...)`, and ARC:** [Structs, Synthesized `copy`, and Classes](structs-and-classes.md)
- **Errors and pattern matching:** [Enums, Optionals, and Pattern Matching](enums-and-matching.md) and [Typed Errors with `Result` and `?`](error-handling.md)
- **Concurrency and isolation:** [Green Threads, `par let`, and Scoped Tasks](green-threads.md), [Task isolation and `move`](isolation-and-sending.md), and [Scoped cleanup, actors, mutexes, and streams](actors-locks-and-cleanup.md)
- **Complete API lookup:** [Standard Library Overview](stdlib/intro.md)
