---
name: finch
description: Write, test and debug projects in the Finch programming language. Use when a task touches .finch files or finch.toml, asks for a Finch program, service, CLI or library, or shows a finch, finchc or E0xxx compiler error. Covers syntax that differs from Swift, error handling, tasks and sharing rules, project layout and the check, lint and test loop.
---

# Writing Finch

Finch looks like Swift and is not Swift. It compiles to a native binary,
runs green threads like Go and reports failures as `Result`. Trust the
compiler over habits from other languages, and check early.

## Work in a loop

```sh
finch new my_app          # or: finch new --lib my_lib
finch check               # fastest: types, sharing and cleanup, not tests
finch test                # unit tests in src/, integration tests in tests/
finch lint --deny-warnings
finch fmt                 # rewrites files in place
finch run -- arg1 arg2
```

- Run `finch check` after each small step. Fix syntax errors (`E00xx` and
  `E01xx`) first, even when they are listed second. A type error above one
  is often a side effect. Then work from the top.
- `finch check` skips `@Test` functions and `tests/`. Run `finch test`
  after editing a test.
- For one file without a package use `finchc run file.finch`,
  `finchc check file.finch` or `finchc test file.finch`.
- Never guess a standard library name. Look it up in the
  [standard library source](https://github.com/withzombies/finch-lang/tree/main/stdlib)
  or the [guide](https://github.com/withzombies/finch-lang/tree/main/guide/src).
  Each `stdlib/<module>/*.finch` file opens with a working example, and
  public declarations have `///` comments. The compiler supplies
  `json.encode` and `json.decode`, so read the
  [codec chapter](https://github.com/withzombies/finch-lang/blob/main/guide/src/stdlib/codecs.md)
  for those.
- After updating a Finch checkout, rerun `./scripts/install-finch.sh`. The
  compiler embeds the standard library and needs its matching runtime.

## Lay out a project

```text
my_app/
├── finch.toml              [package] name and version
├── src/main.finch          one program, with func main()
├── src/lib.finch           a library, imported by its package name
├── src/bin/server.finch    more programs, run with finch run --bin server
└── tests/api.finch         integration tests of src/lib.finch
```

A package can have a program, a library or both.

A directory is a module. Its files share private names and imports. `pub`
exports a declaration, and fields need their own `pub`.

When `src/lib.finch` exists, `src/main.finch`, `src/bin/` and `tests/` are
separate clients. They `import my_app`, call `my_app.name` and see only
`pub` names. Import the directory `src/store/` as `import my_app.store` and
call `store.name`. Put logic in the library and keep programs thin, so tests
can reach it. A dependency on another local package goes in `finch.toml`:

```toml
[dependencies]
metrics = { path = "../metrics" }
sparrow = { from = "birds" }       # a package from a git repository

[sources.birds]
git = "https://example.org/birds"
version = "0.3.1"   # a release: the tag v0.3.1. Or one of `tag`, `branch`, `rev`
```

`finch add sparrow --git https://example.org/birds` writes these lines with the
newest release, or with `rev` if the repository has none. `finch update` takes
newer releases with the same first number, and `--breaking` any newer one.
`url = "https://…/birds-0.3.1.tar.gz"` in place of `git` names an archive
(`finch add sparrow --url …`). `finch vendor` copies what the lock names into
`vendor/`, and `finch publish` checks a library and makes the tag of its version. After changing `[sources]` or a `[rust]` section, run `finch fetch` and commit
`finch.lock` and `finch-rust.lock`. A package from a repository that has Rust
code needs `rust = ["its_name"]` in `[sources.birds]`. The
project names every repository, also those that only its libraries use. There
is no registry: `sparrow = "0.3"` is an error.

To ship styles, templates or SQL inside the program, name their folder:

```toml
[files]
pages = "public"     # makes the module my_app.pages
```

`import my_app.pages`, then `pages.root()` is an `fs.Root` that can only be read. Everybody who has
the program can read these files, so keep secrets out of the folder. The build lists new files.

## Know the differences from Swift

| Habit | In Finch |
| --- | --- |
| `throws`, `try`, `catch` | Return `Result<T, E>` and propagate with postfix `?` |
| `try fetch().name` | `(fetch()?).name`. `?.` is only for optionals |
| `async`, `await`, `Task {}` | Call the function. Use `par let` or `withScope` to overlap |
| `ok ? a : b` | `if ok { a } else { b }`, which is an expression |
| `switch` | `match value { case .a => 1 case _ => 0 }` |
| `mutating func` | Return a replacement with `self.copy(field: value)` and assign it, `x = x.method()`. This changes the collections in `x` in place, also if `x` is a field of a class or an actor. Do not read `self.items` again after changing it, or it is copied (L0033). For a field, the method must not wait, call an actor or an unknown closure or look at the field, or it copies too (L0034) |
| `extension Type: P` | `impl P for Type {}`, methods in `impl Type {}` |
| `protocol`, `some P` | `trait`, generics such as `<T: P>`, or `any P` |
| `var count: Int { get }` in a protocol | `var count: Int`. A field, a computed or a native property satisfies it |
| `any P & Sendable` | `any P` if the trait says `trait P: Send`, otherwise `any P & Send` |
| `array.append(x)` | `items += [x]`, or `items.appending(x)` inside an expression. `a + b` joins two arrays, `items += x` is an error |
| `names.joined(separator: ", ")` | `names.join(", ")` |
| `rows.sorted { $0.n > $1.n }` | `rows.sorted(by: { a, b in a.n > b.n })` |
| `rows.sorted { ($0.a, $0.b) < ($1.a, $1.b) }` | `rows.sorted(byKey: { row in (row.a, row.b) })` |
| `a.merging(b, uniquingKeysWith: +)` | `a.merging(b) { old, new in old + new }` |
| `counts[key] += 1` | `counts[key] = (counts[key] ?? 0) + 1` |
| `map[key] ??= []`, `x ??= y`, `ok &&= check()` | `map[key] = map[key] ?? []`, `x = .some(x ?? y)`, `ok = ok && check()`. An assignment always stores, so `??`, `&&` and `\|\|` have none |
| `ok &= check()` for a `Bool` | `ok = ok && check()`. For integers every operator has its assignment: `\|=`, `<<=`, `&+=` |
| `text[0]`, `text.count` as bytes | No integer indexing. `text.utf8.count` for bytes |
| `{ $0 + 1 }` | `{ n in n + 1 }` |
| `Double`, `let x: Double = 3` | `Float64`, `let x: Float64 = 3.0`. Convert with `Float64(n)` |
| `let ids: Set<Int> = [1, 2]`, `Set([1, 2])` | `let ids = #{1, 2}`. Empty: `#{}` with a known type, or `Set<Int>()`. Of an array: `Set.from(items)` |
| A field or method without `self` | Always `self.field` and `self.method()` |
| `case 0...5:` | `case let n if (0...5).contains(n) =>` |
| `case .moved(to: let n)` | `case let .moved(n) =>`, without labels |
| Global `var`, `static var` | A constant, an `Atomic` or state passed in |
| `static let` in the type body, `.shared` | `static let` in `impl Theme`, read as `Theme.shared` |
| `return x` into `T?` | `return .some(x)`. A value is not wrapped for you. `finch lint --fix` adds it |
| `x == 3` for an `Int?` | Unwrap first: `if let x, x == 3`, `guard let x else` or a `match` |
| `if let (a, b) = pair()` | The same, also with `_`. A test in the pattern needs `case let .some((1, b))` |
| `user?.address().city` | Repeat it at each step: `user?.address()?.city` |
| Subclassing | None. Use traits and composition |

```finch
import strings

enum OrderError: Equatable, Debug {
    case empty
    case badCount(String)
}

struct Order: Equatable, Debug {
    let item: String
    let count: Int = 1
}

impl Order {
    func adding(_ more: Int) -> Order { self.copy(count: self.count + more) }
}

func parseOrder(_ text: String) -> Result<Order, OrderError> {
    let parts = text.split(separator: " ")
    guard let item = parts.first, !item.isEmpty else { return .err(.empty) }
    if parts.count == 1 { return .ok(Order(item: item)) }
    let count = Int.parse(parts[1]).mapError { _ in OrderError.badCount(parts[1]) }?
    return .ok(Order(item: item, count: count))
}

func describe(_ result: Result<Order, OrderError>) -> String {
    match result {
        case let .ok(order) if order.count > 1 => f"{order.count} of {order.item}"
        case let .ok(order) => order.item
        case .err(.empty) => "nothing"
        case let .err(.badCount(text)) => f"bad count {text}"
    }
}

func main() {
    precondition(describe(parseOrder("tea 2")) == "2 of tea")
    precondition(describe(parseOrder("tea x")) == "bad count x")
    precondition(parseOrder("tea").map { order in order.adding(2).count } == .ok(3))
    var totals: [String: Int] = [:]
    for name in ["a", "b", "a"] { totals[name] = (totals[name] ?? 0) + 1 }
    precondition(totals["a"] == .some(2))
}
```

Details that commonly cost a compile:

- `?` never converts errors. Give each layer an error enum and use
  `.mapError { e in AppError.io(e) }?`.
- An ignored `Result` compiles. Only `finch lint` reports it.
- Defaults of parameters, struct fields and values of enum cases must be constants: literals, lists,
  dictionaries, enum cases and structs with the generated initializer. Calls of functions,
  a handwritten `init`, classes and closures are rejected (E0301). Pass the value when you
  build it. Class and actor fields take any expression, which runs for each object.
- A module `let` and a `static let` take the same constants, also long lists and dictionaries
  (E0405 for anything else). The program makes such a table once, and a read copies nothing.
- A constant has every operator and number conversion of a function body, such as `1 << 12`,
  `a < b` and `Float64(n) * 0.5`. An overflow there is a compile error. Texts join
  with `+`, and `??` works. It has no `+` of lists, no f-string, `if`, `match` or range: write
  the resulting value.
- A `time.Duration` is never negative. A negative number stops the program, so write
  `time.Duration.milliseconds((deadline - now).max(0))`.
- `static let` cannot share its name with a case or a `static func` that can be called
  without arguments, also one of a trait (E0230). Choose another name.
- `case line(width: Int = 1)` is made with `.line()`, never `.line` (E0351). A pattern
  names every value.
- Writing an `init` for a struct removes its generated initializer and
  `copy`. Prefer a `static func` that builds the value.
- An import holds for every file of its folder, under its last name. Two imported modules
  with one last name, as in `app.a.pages` and `app.b.pages`, are an error (E0283).
- A pattern in `let`, `var` or `for` must match every value (E0312). `let .ok(v) = r` is an
  error: use `guard case let`, `if case let`, `match` or `?`. Tuples are fine.
- Join patterns with `|`, as in `case .a | .b => 1`. A comma is an error.
- A `match` arm holds an expression. Put a statement in braces:
  `case .err(_) => { return 0 }`.
- Labels are part of a name. `func f(_ x: Int, at y: Int)` is called
  `f(1, at: 2)`. There is no overloading by type.
- The first trailing closure has no label, also for a function field of a struct's
  generated initializer (`copy` keeps the label). Later ones keep theirs. In an
  `if`, `guard`, `while`, `for` or `match` header, bind a call with a
  trailing closure first. Otherwise you may see a false error about a
  missing method or wrong labels.
- No own type, trait, alias, free function, generic parameter or imported module can
  have the name of a built-in type, such as `Map`, `Set`, `Result` or `Int` (E0209).
- A set with items is no constant (E0301), only `#{}` is one. In a struct leave the
  default out and add a `static func`. Fields of classes and actors take it.
- Arithmetic traps on overflow. Use `&+`, `&-` and `&*` to wrap. Convert
  number types explicitly with `Int(x)`.
- A struct gets `+`, `-`, `*`, `/`, `%` from `Addable`, `Additive`,
  `Multiplicative`, `Divisible`, `Remainder`, and unary `-` from `Signed`. With
  `Zero`, `items.sum()` works. One `impl Signed` may hold `adding`,
  `subtracting` and `negated`. A generic function asks only for what it uses.
- After `import collections`, a struct gets `x[key]` from `Lookup`, `x[key] = v`
  from `Keyed` (write `get`, `updating(_:_:)`, `removing`), `x[i]` and `x[i] = v`
  from `Indexed` (write `item(at:)`, `updating(at:_:)`), and literals from
  `ListLiteral` or `KeyedLiteral` where its type is written. As a default or a
  module constant only `[]` and `[:]` work, and mean `T()`. In `updating`, write
  `map[key] = change(map[key])`, or the old value is copied.
- NaN is last and equal to itself in `sorted`, `max`, keys and generic code.
  `<` and `==` on two `Float64` follow IEEE 754.
- `f"{price:.2f}"` formats and `f"{name:<{width}}"` pads. `f"{items!r}"`
  prints collections and `Debug` types. `"\(value)"` is an
  error (E0014). A plain field needs `Display`, so write `{name ?? "none"}`
  or `{name!r}` for an optional. Without the `f`, `"{x}"` prints as written.
- Strings compare by bytes and iterate by visible character.
- The generated initializer of a public type is private to its module if a
  field without a default is private, and for every class and actor. Offer
  a `pub static func` or a function that builds it.
- Dictionaries and sets have no order. It changes with every edit, and in a
  release build with every start. Sort before you print, compare text or sign:
  `set.toArray().sorted()`, `dict.keys().sorted()`. If a test fails only
  sometimes, repeat it with the `FINCH_HASH_SEED=...` from its report.
- `import collections` has a `Deque<T>` for a queue, `DefaultDict<K, V>(fallback: 0)`
  for a counter with `seen = seen.updating(key) { n in n + 1 }` and
  `seen.value(for: key)`, `OrderedDict` and `OrderedSet`, which keep the order, and
  `PriorityQueue<T>` with the smallest item in `first`. `x[key]`, `x[i] = v` and
  literals work as for native types: `var line: Deque<Int> = [1]`. All are values:
  `line = line.appending(x)`. Keep one in a local variable or a `Mutex`, because
  every change to a field of a class or actor copies it, and under a lock use
  `inserting` instead of `updating`. A function for all
  collections takes `<C: collections.Container>`.
- Reading a dictionary gives an optional. An array index out of range traps.
  Use `first`, `last` or `slice` when unsure.
- `range.lowerBound` and `range.upperBound` read the ends of `a...b` and `a..<b`.
  Only a range of integers can be walked. `contains` works for any `Comparable`.

## Return errors from main

`main` can return a `Result`. An error prints to stderr and exits 1. Give
the error a `Display` implementation to choose the message. Otherwise users
see its `Debug` text, or just the type name if it has neither. Every
library error has a message, so write `f"cannot save: {error}"`. Use
`f"{error!r}"` to see its case. A derived `Debug` prints every field, so
write your own for a type that holds a secret.

```finch
import fs

enum AppError {
    case read(FsError)
}

impl Display for AppError {
    func description() -> String {
        match self {
            case let .read(e) => "could not read the file: " + e.description()
        }
    }
}

func main() -> Result<Void, AppError> {
    let saved = fs.readString("no-such-settings.txt").mapError { e in AppError.read(e) }
    precondition(saved.isErr)
    return .ok(())
}
```

Use `Result` for anything input, I/O or timing can cause. Keep
`precondition` for programmer mistakes. A trap prints its cause and source
line to standard error.

## Read arguments

```finch
import cli

func command() -> cli.Command {
    cli.Command.new("count")
        .option(cli.Opt.int("top", default: 5, nonNegative: true))
        .flag(cli.Flag.bool("json"))
        .arg(cli.Arg.required("file"))
        .allowRest()
}

func main() -> Result<Void, cli.CliError> {
    let args = command().parseArgs(["--top", "2", "a.log", "b.log"])?
    precondition(args.int("top") == 2 && !args.bool("json"))
    precondition([args.arg("file")].appending(contentsOf: args.rest) == ["a.log", "b.log"])
    return .ok(())
}
```

Call `parseProcess()` in a real program. When `helpRequested` is true, print
`command().helpText()`. For an option of any other type, declare
`cli.Opt.string` and read it with `matches.value<UInt16>("port")?`, which
returns an optional. A type of your own works after `impl FromText for T`
(from `strings`) with `static func parse(_ text: String) -> Result<T, E>`.
The [cli chapter](https://github.com/withzombies/finch-lang/blob/main/guide/src/stdlib/cli.md)
covers subcommands.

## Overlap work

Any function can wait. `par let` runs a fixed number of calls together.
`withScope` starts as many as the data needs and waits for them all. No
task outlives its scope.

```finch
import tasks
import time

func price(_ item: String) -> Result<Int, String> {
    tasks.sleep(time.Duration.milliseconds(1))
    if item.isEmpty { return .err("no item") }
    return .ok(item.utf8.count)
}

func quote() -> Result<Int, String> {
    par let tea = price("tea")?
    par let cake = price("cake")?
    return .ok(tea + cake)
}

func main() {
    precondition(quote() == .ok(7))
    let total = Atomic(0)
    withScope { scope in
        for item in ["tea", "cake"] {
            scope.spawn { _ = total.add(price(item).unwrapOr(0)) }
        }
    }
    precondition(total.read() == 7)
    let late = tasks.withTimeout(time.Duration.milliseconds(5)) { () -> Result<Int, String> in
        tasks.sleep(time.Duration.seconds(5))
        return .ok(1)
    }
    precondition(late.isErr)
}
```

With `?` on a `par let`, the first failure cancels the other calls and
returns. Without it, you get each `Result` to inspect.

To transform a collection, use `items.parMap(limit: 8) { ... }`. Results
arrive in completion order. `parMapOrdered` keeps the input order. For one
limit across several stages, use `tasks.withPool(limit:)`. To guard a scarce
resource, use `Semaphore.withPermit`.

## Choose what to share

| Need | Use |
| --- | --- |
| Data, messages, configuration | `struct` |
| A counter | `Atomic<Int>` |
| One value with a short update | `Mutex<T>` and `withLock`, owned by a class |
| A decision and its update together | `actor` |
| A shared client made of fixed, shareable fields | `class` with `let` fields |
| The answers of slow work, for a while | `sync.Cache` |
| A file that several tasks read | `io.SharedFile`, with a reader in each task |
| Private mutable state in one task | `class` with `var` fields |

```finch
actor Seats {
    var left: Int
}

impl Seats {
    // The check and the update happen in one turn.
    func take() -> Bool {
        if self.left == 0 { return false }
        self.left -= 1
        return true
    }
}

func main() {
    let seats = Seats(left: 1)
    par let first = seats.take()
    par let second = seats.take()
    precondition(first != second)
}
```

An actor runs one whole method at a time, including its waits. Ask it for
a snapshot, then do slow I/O outside.

The compiler rejects unsafe sharing. Do not work around it. Pick the fix
that matches the intent:

- **`E0421` or `E0423`, cannot share across tasks.** The value reaches a
  `var` field, a stored closure or a handle owned by one task. Send a copy
  of the data, turn the class into an actor, or open the handle inside the
  task. If one child needs the object, or the message says `requires move`,
  write `move x`.
- **`E0422`, writing a captured `var` from another task.** Use an `Atomic`,
  or return each result with `par let` or `parMap` and combine them after.
- **`E0410`, used after a move.** `move x` gave the object away, and its
  aliases with it. Return it from the child or create a fresh one.
  For a stored closure, or a closure parameter in a trait that runs on
  several tasks, declare the type as `((Int) -> Int) & Send`. Ordinary
  function parameters need no mark.
- **`E0424`, a closure that moves a capture may run twice.** Create the
  object inside the closure, or call the closure once.
- **`E0412`, moved while something else can still use it.** If a child is
  using it, move it after that scope ends. If another object stores it, move
  that object instead. Otherwise share it.

```finch,compile_fail
class Counter { var count: Int }

func bump(_ counter: Counter) -> Int {
    counter.count += 1
    return counter.count
}

func main() {
    let counter = Counter(count: 0)
    par let first = bump(counter)
    par let second = bump(counter)
    print(first + second)
}
```

Do not write a cache from a `ConcurrentMap`. It loads a value once for each caller
and grows without a bound. `sync.Cache` loads each key once and shares the result:

```finch
import sync
import time

func main() {
    let sizes = sync.Cache<String, Int, String>.new(
        atMost: 1_000, lasting: time.Duration.minutes(5))
    precondition(sizes.get("a") { .ok(3) } == .ok(3))
    precondition(sizes.get("a") { .ok(4) } == .ok(3))
    sizes.forget("a")
    precondition(sizes.get("a") { .err("offline") } == .err("offline"))
}
```

Put everything that the answer depends on into the key. Call `forget` after a
change is saved. A load must not ask for its own key.

## Let the library close resources

- For just the result, call `fs.readString(path)`, `http.get` or
  `process.run`. Nothing stays open.
- A handle opened in a function closes when its last reference goes away,
  including on an early `?`. Reading a file and returning needs no cleanup.
- When the end point matters, use a block such as `io.withReader` or
  `socket.use`. It closes the handle on return, error and cancellation. A
  reference kept after the block returns `.err(.closed)`.
- `db.withRows(text, params: []) { rows in ... }` reads a large result one row at a
  time. Each item is a `Result`, so write `let row = row?`. `rows.tryParMapOrdered`
  uses every core. The block holds the connection: a second statement on it, or on
  its pool, returns `.busy`.
- `db.insertRows(birds, into: "birds", columns: ["name", "weight"]) { bird in .ok([.text(bird.name), .int(bird.weight)]) }`
  stores many rows, all or none, on every database. It is `COPY` on PostgreSQL. The items can be
  an array, a stream or the rows of another `withRows`. For any other statement use `sql.execBatchTransactional`.
- `query` and `withRows` only read. Use `execute` to write, and `executeReturning` for
  `INSERT ... RETURNING`: `(db.executeReturning(text, params: p)?).one { row in ... }`. A function
  that only reads takes `DB: sql.SqlReader`, one that writes takes `DB: sql.SqlExecutor`.
- `sql.withTransaction` commits when its block returns `.ok` and rolls back
  after an error.
- To hear from PostgreSQL or Redis, write `pool.withMessages(from: "sightings") { events in ... }`.
  Each event is a `Result`. Load the state at every `.refresh(_)`, which comes first and after
  each gap, and handle `.message(text)`. Send with `postgres.notify(tx, channel:, text)` or
  `store.publish(channel, text)`. `LISTEN` through `execute` is an error. Listen outside of
  `withTransaction`. A test takes `pubsub.InMemoryChannels()`.
- Write `scoped { ... } onExit: { ... }` only for cleanup that no library
  call covers.

## Encode JSON

```finch
import json

struct Profile: Equatable, Debug, Encode, Decode {
    let name: String
    let retries: Int = 3
    let note: String? = nil
}

func main() {
    let read: Result<Profile, JsonError> = json.decode(#"{"name":"Ada"}"#)
    precondition(read == .ok(Profile(name: "Ada")))
    let extra: Result<Profile, JsonError> = json.decode(#"{"name":"Ada","age":3}"#)
    precondition(extra.isErr)
}
```

Unknown and duplicate keys are errors. For another service's responses, pass
`ignoringUnknownKeys: true`. A field or a value of an enum case may be missing only if it has
a default, and that includes optionals. `f"{error}"` describes a `JsonError` with its
place, as in `invalid JSON value at birds[3].name: String`. `error.path()` gives
only the place, as text or as `steps` of `.key(String)` and `.position(Int)`.

Name the result type before chaining. `json.decode(text).mapError { ... }`
cannot infer it, so bind `let read: Result<Profile, JsonError>` first.

## Log without leaking secrets

```finch
import log
import mem

func main() {
    let logger = log.consoleLogger(target: "auth")
    let password = mem.Secret("hunter2")
    logger.info("signed in", attrs: [
        log.Attr.str("user", "wren"),
        log.Attr.secret("password", password),
    ])
    precondition(f"{password!r}" == "[REDACTED]")
    precondition(password.expose() == "hunter2")
}
```

- Every log value is printed unless you mark it. Use `log.Attr.secret` and
  `trace.TraceAttr.secret` for tokens, cookies and personal data. Never put
  them in the message text.
- Wrap a credential in `mem.Secret` where it enters the program. Printing,
  encoding or comparing it does not compile. `expose()` returns the value.
- Debug output of a request hides `Authorization` and cookies and prints every
  other header. Mark one with `.withHeader("X-API-Key", mem.Secret(key))`.
- `mem.SecretBytes` overwrites its bytes on the last release. The `String` or
  array it was made from is not wiped.

## Test

```finch
func clamp(_ port: Int) -> Int { if port < 1 { 1 } else { port } }

@Test(arguments: [(0, 1), (443, 443)])
func clampsPorts(_ given: Int, _ expected: Int) {
    #expect(clamp(given) == expected)
}
```

- Put a test beside the code it covers, or in a file whose name ends in
  `_tests.finch`. Everything in such a file is for tests: helpers, types and a
  plain `import`. Ordinary code cannot use it (`E0207`). `pub` shares a helper
  with the tests of other modules in the package. In an ordinary file, use
  `@Test import` for modules only tests need. `finch test` compiles only the test programs that
  changed and says which. `finch test name` runs every test whose name contains `name`,
  and succeeds when none do.
- `@Test(arguments: 1...24)` gives one case for each number.
- To check something for many values, take `_ draw: testing.Draw` as the only parameter:
  `let names = draw.list(upTo: 4) { draw.text(upTo: 9) }`. The test runs 1,000 times, and a
  failure is made as small as possible. There are also `int(in:)`, `bool()`,
  `float(in:)`, `anyFloat()`, `text(upTo:of:)`, `bytes(upTo:)`, `pick(items)` and
  `for _ in draw.steps(upTo: 60)`. For own types write a function that takes the `Draw`.
  `@Test(tries: 20)` is for a slow test. `finch test --seed 7 --tries 100000` tries other
  values. `testing.skip` after a draw leaves out one try, so draw values that fit instead.
- To test a system with state, draw a step in each round of `draw.steps`, from all members
  and before you look at the state, and `continue` if the step does not fit. Then a failure
  gets small. After each step check that what is in memory equals the same thing loaded
  afresh. For a slow one use `@Test(tries: 200, limit: .minutes(2))`.
- A test returns nothing or `Result<Void, E>`. With a `Result`, use `?` in the
  body and end with `return .ok(())`. A returned `.err` fails the test.
- A failed `#expect` shows its parts and the test goes on. Write one check for
  each fact, as in `#expect(birds.contains("Wren"))`. No message is needed.
- Unwrap in a test with `let row = #require(rows.first())`. It takes an optional
  or a `Result` and ends the test on `nil` or `.err`, with cleanup. Write
  `#require(rows.count == 2)` before you read `rows[1]`. A helper that finds
  nothing calls `testing.fail("why")`. Never write
  `guard let row = ... else { #expect(false); return }`.
- Wait for another task with `let ready = sync.Gate()`, `ready.open()` and
  `#require(ready.wait(within: time.Duration.seconds(10)))`. Only if nothing can
  tell you, ask again with `#require(testing.eventually { fs.exists(path) })`.
  Never write `while !done { tasks.yieldNow() }`.
- A value with a `Drop`, such as `tempfile.TempDir`, cleans up on its own, also after
  `#require`. For cleanup that has to wait: `testing.afterwards { ... }`.
- A test that needs a server or a tool calls `testing.skip("set BIRDS_PORT")`
  where it is missing, and never returns silently. `--deny-skips` refuses that.
- Each case runs in a process of its own, several at a time, with a `TMPDIR` of
  its own and 60 seconds. `@Test(limit: .minutes(5))` gives it more,
  `@Test(memory: .mib(64))` makes it fail above that much memory, and
  `@Test(alone: true)` is for a case that measures real time. Cases that share a
  database table or a fixed file name each get `@Test(sharing: "postgres")`: the same
  text never runs at the same time, all others run beside it. `finch test --jobs 1`
  runs one after the other, and `--repeat 50 name` looks for a race.
- Files directly in `tests/` are separate programs. Put what they share into
  `tests/support/` as `pub` functions and write `import support`. No `@Test`
  there.
- A helper may hold the checks. A failure shows how the test called it.
- For files, use `tempfile.withTempDir { dir in ... }`.
- For a route, call `router.handle(request)` without a socket. For a real connection,
  use `http.withServer(router) { address in http.get(address + "/") }`. Another kind of
  server binds port 0. Read `localPort()`, and never sleep to wait for readiness.
- A double is a type you write, with one `testing.Answers` for each method: `.always(x)`,
  `.by { question in ... }` or `.inTurn([a, b])`. Its method is `self.sent.call(question)`.
  Check `asked()` and `left()`. A call without an answer ends the test.
- `http.MockHttpTransport` and `sql.MockSqlDb` arrange the same way:
  `mock.inTurn(.get, "/stock", [.fail(.timeout), .respond(http.Response.ok("4"))])`,
  `db.always("UPDATE", .exec(rowsAffected: 1, lastInsertId: nil))`. `http.mockClient` is short
  for fixed `GET` responses. `process.MockProcessRunner(runs: testing.Answers.inTurn([...]))` and
  `watch.MockWatcher(testing.Answers.inTurn([...]))` take them at the start.

## Find missing tests

`finch test --coverage` runs the tests and then lists the code that none of them came to:
functions that no test calls, branches that never run, a right side of `&&` or `||` that never
decides, and a `?` that never fails. A value of `??` or `?.` that is never missing is only counted. Use it first. It says nothing about code that runs
while nobody checks its result.

- A name, `--lib` or `--test` lists what the chosen tests do not reach. `-v` adds a share for
  each file, and lists the values that are never missing.
- `finch test --coverage --changed main --deny-untested` looks only at lines that differ from a
  branch, committed or not, and fails if a test is missing there. `finch mutate --changed main`
  compares in the same way. `--lcov target/coverage.info` also writes a file for editors.
- For code that is not worth a test, write `// finch-coverage: allow(untested)` with a reason
  above the line.

`finch fuzz NAME --for 10m` searches for values with which a test with a `testing.Draw` fails.
It saves the smallest in `tests/failures/`, and `finch test` runs that file from then on: repair
the code and commit both. A file that no longer fits its test is skipped.

`finch mutate` changes the package in small ways and runs the tests that come to each
changed place. `finch mutate src/ports` changes one folder or file.

- An entry such as ``src/lib.finch:1: `asRoot || port >= 1024` could be `port >= 1024` `` with
  `it never gives another value` asks for a test in which the two differ, here one with
  `asRoot`. Add the test, and the entry is gone.
- `no test comes here` asks for the first test of that code.
- Some changes make no difference to anybody. Leave these entries, or write
  `// finch-mutate: allow(side)` with a reason above the line. There is no score to reach.
- `` `sql.withTransaction(db) { ... }` could be `body(db)` `` ends with the missing test, such as
  `Let the second statement fail`. `could be left out` means that no test needs the statement.
- `--all` shows every entry of a line, `--list` runs nothing, and `--only border,equal`
  picks kinds. `--also border,number` adds kinds that do not run by default. `--deny-missed` fails.

## Read next

- HTTP and WebSocket services: [references/services.md](references/services.md)
- [Syntax at a glance](https://github.com/withzombies/finch-lang/blob/main/guide/src/syntax.md)
  and [examples](https://github.com/withzombies/finch-lang/tree/main/examples)
- [Isolation and `move`](https://github.com/withzombies/finch-lang/blob/main/guide/src/isolation-and-sending.md)
- [Calling Rust crates](https://github.com/withzombies/finch-lang/blob/main/guide/src/rust-interop.md)

Before you finish, run `finch fmt`, `finch lint --deny-warnings` and
`finch test`, and report what each printed.
