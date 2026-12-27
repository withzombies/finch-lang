# Standard library guides

Start with a task below. For an exact signature, [search the API reference](../api/index.md).
Each module page links to the source and to examples that compile with this book.

## How the Standard Library Is Organized

Every Finch source file has the [prelude](prelude.md). It provides `print`, `assert`,
`precondition`, `scoped` and `withScope`, along with types such as `String`,
`Array` and `Result`. Some types, including `Mutex`, `Stream` and
`IOError`, are also available by their short names. Import the module
when you qualify a name (`sync.Mutex`) or use its other functions
(`sync.withLocks`).

```finch
import strings

func main() {
    let name = strings.splitOnce("bird:finch", separator: ":")
    precondition(name?.1 == .some("finch"))
}
```

In this example, `String` and `precondition` come from the prelude.
[`splitOnce`](../api/strings.md#api-strings-splitOnce) belongs to `strings`.

### Standard Library Modules at a Glance

| I want to… | Start here |
| --- | --- |
| Pick a data type | [Numbers](primitives-and-math.md), [decimals and money](decimal-and-money.md), [collections](collections.md), [optionals and errors](option-and-result.md) |
| Work with text | [Unicode](strings.md), [formatting](fmt.md), [terminal output](term.md) |
| Process a sequence | [Ranges](ranges.md), [iterators](binary-and-bignum.md#composable-sequence-algorithms-import-iter), [streams](streams.md) |
| Share work safely | [Choosing a struct, class or actor](../choosing-a-type.md), [tasks](tasks.md), [locks](sync.md) |
| Work with the operating system | [Paths](path.md), [files](fs-and-process.md), [processes](process.md), [CLI arguments](cli.md) |
| Build a network client | [Sockets](io.md), [IP and DNS](ip-and-dns.md), [URIs](uri.md), [TLS and HTTP](tls-and-http.md), [WebSockets](websocket.md) |
| Build a network server | [HTTP routes](tls-and-http.md#serving-until-cancellation), [WebSockets](websocket.md#accept-connections-on-a-server), [sockets](io.md) |
| Store or exchange data | [Codecs](codecs.md), [binary formats](binary-and-bignum.md), [archives](archives.md), [databases](sql-and-redis.md) |
| Hear from PostgreSQL or Redis when something happens | [Listening for messages](listening.md) |
| Write a client for another kind of server | [Writing a driver](writing-a-driver.md) |
| Measure and observe a program | [Time](time.md), [logging and tracing](observability.md) |
| Generate an ID or digest | [Randomness and UUIDs](random-and-identifiers.md), [hashing and cryptography](security-and-text.md) |

### Reading the source

The `Source` link on a declaration opens the defining line. A module can
span several files. For instance, [`http`](../api/http.md) puts request
options in `request.finch` and the client in `http.finch`. Each file starts
with a runnable example. The `///` comments also appear in editor hovers.

The compiler supplies some types and methods directly, including `String`
and `json.decode`. Their signatures come from the same compiler that
checks your program. A Rust implementation still has a Finch signature.

## Value vs. Reference Semantics

Use a **`struct`** for a value, a **`class`** for identity and an **`actor`**
for decisions that must run one at a time. A shared class can handle
overlapping requests if its stored state is safe to share. The [last-seat
example](../choosing-a-type.md) shows how to keep slow calls outside a
lock or actor turn.

- A copy of a value preserves references stored inside it. Two copies of a struct can refer to the same class.
- `String`, `Array`, `Dictionary` and `Set` use copy-on-write buffers. Copying the collection initially shares the buffer. Mutation can reuse it when exclusive or copy it when another value still needs it. The runtime can switch an exclusive buffer to local reference counting and promote it again before sharing.
- A few types such as `Scope` and `Reader` stay on one task. See [the list and its reasons](../isolation-and-sending.md#types-that-stay-on-one-task). Shareable handles include `Atomic<Int>`, `Mutex<T>` when `T: Send`, `Semaphore`, `sync.Gate`, `Service<State>`, `Pool`, `Cancellation`, `Socket` and `Listener`.

## `Send` and Isolation Contracts

Finch guarantees memory safety and data-race freedom in safe code through compile-time `Send` derivation (see [Task isolation and `move`](../isolation-and-sending.md) for the tutorial walkthrough):

- `Send` is **compiler-derived** and cannot be implemented manually (`impl Send for T` is rejected).
- Primitives, `String`, tuples of `Send` types, `struct`s and `enum`s whose stored fields are all `Send`, and `Array`/`Dictionary`/`Set`/`Optional`/`Result`/`Stream` of `Send` elements are automatically `Send`.
- `Service<State>` is **always `Send`** even when `State` is a task-local `class`, because `State` lives exclusively on the service's single owner task.
- Unrestricted closures `(A) -> B` are not `Send` at the type level; the compiler verifies task-crossing closures (`scope.spawn`, `par let`, `parMap`, `Service.call`, `parRace`) directly at call sites and through forwarding helpers.
- Moving a reference with `move` invalidates the original binding and its aliases. Independent copies of value types survive.

## Exit-Action (`onExit` and `Drop`) Safety Contracts

Use the operation that manages the resource when one is available.
For example, `io.withReader` closes a file, `socket.use` closes an
accepted connection, and `semaphore.withPermit` releases the permit.
See [Who closes the resource?](resource-lifetimes.md) for the full audit.

Cleanup code inside [`scoped { ... } onExit: { ... }`](prelude.md#scoped) and [`Drop.drop()`](prelude.md#drop) is statically checked by the compiler to be **bounded, infallible, and non-suspending** (see [Scoped cleanup, actors, mutexes, and streams](../actors-locks-and-cleanup.md) for guided examples):

- **Allowed inside `onExit` / `Drop.drop()`**: local value computation, `assert`, `precondition`, checked/saturating/clamping integer operations, `.stream()`, `Pool.limit()`, `Atomic` (`read`, `add`, `fetchAdd`), `Cancellation` (`cancel`, `isCancelled`), `Semaphore.release()`, `sync.Gate.open()`, `Socket.close()`, `Socket.reset()`, `Listener.close()`, `Listener.localPort()`, `File.close()`, `Feeder.close()`, and user functions whose transitive call graph is proven exit-safe.
- **Rejected inside `onExit` / `Drop.drop()`**: operations that park or suspend (`print`, `tasks.sleep`, `tasks.yieldNow`, `tasks.withTimeout`, `Mutex.read`/`update`/`withLock`, `sync.withLocks`, `Semaphore.acquire`/`withPermit`, `sync.Gate.wait`, `Service.call`, `.batched`, `.toArray` on a stream, `Feeder.push`, `Feeder.pushAll`, socket/file read/write/accept/connect), operations that spawn child tasks (`withScope`, `scope.spawn`, `scope.serve`, `tasks.withPool`, `streams.worklist`, `parRace`, `parMap`, `parMapOrdered`, `parReduce`, `parEach`, `streams.merge`, `.buffer`, `.latest`), and unaudited foreign calls.

Each API section in this reference notes both its **`Send`** status and its **`onExit` safety**.

## Running Tests with `finch test` and `finchc test`

Finch packages and standalone files use `@Test` functions and `#expect(...)` assertions (see [Testing, Formatting, and Editor Setup](../testing-formatting-and-editors.md)):

```finch
@Test
func additionWorks() {
    #expect(19 + 23 == 42)
}
```

- **Package or workspace tests (Cargo-style)**:
  ```sh
  finch test
  finch test --workspace
  finch test -p my_pkg part_of_a_name
  ```
- **Single-file compiler test runner**:
  ```sh
  finchc test my_test.finch
  ```
- **Formatting checks**:
  ```sh
  finch fmt --check
  ```

## Reading Signatures in This Reference

Finch uses **ordered argument labels** as part of a callable's name:

- A parameter written `_ value: T` omits its label at the call site: `f(x)`.
- A parameter written `limit: Int = 0` requires the label when supplied (`limit: 8`) and may be omitted when a default is specified.
- The first trailing closure is written unlabeled; subsequent trailing closures carry their parameter label in declaration order (as in `scoped { ... } onExit: { ... }`).
- `Result<T, E>` always spells both success and error types explicitly. Propagation uses postfix `?`, and member access after propagation uses parentheses: `(fetchUser()?).name`.
