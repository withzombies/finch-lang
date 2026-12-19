# Standard Library Overview

Welcome to Part VI of **The Finch Programming Language**: the API reference for the **Finch Standard Library**. This reference documents every prelude function, core type, trait, and standard module included with Finch. If you are new to the language, start with [Welcome to Finch](../intro.md) in Part I.

## How the Standard Library Is Organized

Finch organizes its standard library into two parts so everyday code stays concise while concurrency, I/O, math, text utilities, collections, and serialization boundaries remain explicit:

| Part | Availability | Modules / Contents |
| :--- | :--- | :--- |
| **Prelude** | Always in scope (no `import` needed) | Five functions (`print`, `assert`, `precondition`, `scoped`, `withScope`), core traits (`Equatable`, `Hashable`, `Comparable`, `Display`, `Debug`, `Default`, `Iterable`, `Cursor`, `Drop`, `Send`, `Encode`, `Decode`, `Encoder`, `Decoder`, `RecordDecoder`), primitives, `String`, `Array`, `Dictionary`/`Map`, `Set`, `Optional`, `Result`, `Never`, `Field`, `Ordering`, `NormalizationForm`, `Range`/`ClosedRange`, and core handle/error types. |
| **Standard Library Modules** | Explicit `import <module>` | [`tasks`](tasks.md), [`sync`](sync.md), [`streams`](streams.md), [`io`](io.md), [`time`](time.md), [`math`](primitives-and-math.md#checked-math--numeric-utilities-import-math), [`strings`](strings.md#integer-parsing-formatting--text-utilities-import-strings), [`collections`](collections.md#sequence-algorithms--additional-containers-import-collections), [`json`](codecs.md#json-module), [`codec`](codecs.md#round-trip--patch-helpers-import-codec), [`uri`](uri.md), [`cli`](cli.md), [`fmt`](fmt.md), [`term`](term.md), plus the full domain modules listed below. |

### Reading the source

In a Finch checkout, open `stdlib/README.md` for a map of the source.
For example, `stdlib/http/http.finch` introduces the client,
`request.finch` documents request options and `client_tests.finch` shows
how a client behaves on success and failure. All three belong to `http`.
The `///` comments above public declarations also appear in editor hovers.
The `math`, `strings` and `collections` modules each have their own files in
`stdlib/core/`.

### Standard Library Modules at a Glance

```finch
import tasks
import sync
import streams
import io
import time
import math
import strings
import collections
import json
import codec
```

| Module | Key APIs | Reference Chapter |
| :--- | :--- | :--- |
| `import tasks` | `Scope`, `par let`, `withScope`, `Pool`, `withPool`, `Combinable`, `Cancellation`, `CancellationError`, `withTimeout`, `TimeoutError`, `withCancellation`, `parRace`, `sleep`, `yieldNow`, `RetryPolicy`, `retry`, `retryWithPolicy`, `parMapFallible`, `parFilter` | [Structured Concurrency (`tasks`)](tasks.md) |
| `import sync` | `Atomic<Int>`, `Mutex<T>`, `sync.withLocks` (2–10 locks), `Semaphore`, `Service<State>`, `StartupError`, `ServiceError`, `ConcurrentSet<T>`, `ConcurrentMap<K, V>`, `OnceFlag`, `TokenBucket`, `BoundedQueue`, `ActorCell` | [Synchronization & Services (`sync`)](sync.md) |
| `import streams` | `Stream<T>`, `Feeder<T>`, `.stream()`, `streams.worklist`, `streams.chain`, `streams.zip`, `streams.merge`, `.buffer(capacity:)`, `.latest()`, `.parMap(limit:maxInFlight:)`, `.parMapOrdered(limit:maxInFlight:)`, `.tryMap`, `.tryParMap`, `.tryParMapOrdered`, `.parReduce(...)`, `.parEach(limit:)`, `.batched(size:flushAfterMs:)`, `takeStream`, `dropStream`, `foldStream`, `countStream`, `anyStream`, `allStream`, `collectFallibleStream` | [Streams & Pull Iteration (`streams`)](streams.md) |
| `import ranges` | Lazy views over an iterable, including mapping, filtering and taking a prefix | [Ranges and lazy views](ranges.md) |
| `import ip`, `dns` | Numeric addresses, networks, endpoints and name resolution | [IP addresses and DNS](ip-and-dns.md) |
| `import path` | Inspect and rebuild POSIX names with `parse`, `join`, `split`, `isAbsolute`, `normalize` and `relative` | [Paths](path.md) |
| `import io` | Non-blocking `Listener`, `Socket`, task-local `File`, `Reader`, `IOError`, `withFile`, `withListener`, `withConnection`, `sendAndReceiveLine`, `HostPort`, `AddrParseError`, and POSIX path helpers | [Non-Blocking I/O & Paths (`io`)](io.md) |
| `import time`, `import datetime` | `Duration` plus Jiff-inspired misuse-proof `Instant`, `CivilDate`, `CivilTime`, `CivilDateTime`, `Span`, `TimeZone` (IANA TZif), `Zoned` (RFC 9557), `Clock` | [Time, Duration & Calendar](time.md) |
| `import math` | `MathError`, `abs`, `signum`, `min`, `max`, `clamp`, `checkedClamp`, `gcd`, `lcm`, `checkedPow`, `divEuclid`, `remEuclid`, `isEven`, `isOdd`, `isPowerOfTwo`, `nextPowerOfTwo`, `midpoint`, `sumInts`, `productInts`, and native libm transcendentals | [Primitives & Math](primitives-and-math.md#checked-math--numeric-utilities-import-math) |
| `import strings` | `ParseIntError`, `parseInt`, `formatInt`, `padLeft`, `padRight`, `trimPrefix`, `trimSuffix`, `splitOnce`, `lines`, `words`, `repeatString`, `commonPrefix`, `isAscii`, `isAsciiDigits`, `countOccurrences`, `reverseClusters` | [UTF-8 Strings & Text](strings.md#integer-parsing-formatting--text-utilities-import-strings) |
| `import collections` | `Pair`, `Either`, `Queue`, `Stack`, `Counter`, `MultiMap`, `count(_:where:)`, `chunked`, `windowed`, `partitioned`, `deduped`, `zipArrays`, `binarySearch`, `groupBy`, `invertMap`, `frequencies`, `zipOptions`, `zipResults`, `collectResults`, `partitionResults`, `flattenOption`, `minByKey`, `maxByKey`, `isSorted`, `hashCombine` | [Collections & Containers](collections.md#sequence-algorithms--additional-containers-import-collections), [Optional, Result & Algebraic Helpers](option-and-result.md#algebraic-types--batch-combinators-import-collections), [Prelude & Core Traits](prelude.md#comparison-hashing--trait-utilities-import-collections) |
| `import json`, `toml`, `asn1`, `encoding`, `codec` | Strict `json.encode`/`decode`, TOML v1.0 (`toml`), ASN.1 DER & PEM (`asn1`), Hex/Base64/Base32/URL/CSV (`encoding`), and `codec` helpers | [Codecs & Data Formats](codecs.md) |
| `import bytes`, `endian`, `mem`, `bits`, `bignum`, `iter` | `ByteWriter`/`ByteReader`/`pack`/`unpack`, constant-time `mem.constantTimeEq`/`SecretBytes`/`Slab`/`BytePool`, `bits.countOnes`, `num-bigint`-backed `BigUInt`/`BigInt`/`BigDecimal`, functional `iter` | [Binary Data, Memory, Iterators & Big Numbers](binary-and-bignum.md) |
| `import fs`, `tempfile`, `watch` | `FileSystem`, `MemFs`, directory roots, scoped temporary files and persistent file watches | [Files and watching](fs-and-process.md) |
| `import process`, `shlex` | Command text, argument lists, native pipelines, streaming output, scoped children and signal subscriptions | [Programs, pipes and command text](process.md) |
| `import random`, `uuid` | Seeded sampling, shuffling and OS-backed UUIDv4 and UUIDv7 values | [Sampling and identifiers](random-and-identifiers.md) |
| `import archive`, `tar`, `zip` | Sequential tar and seekable ZIP readers, streaming writers, `Limits`, `archive.extract` into a new directory under an open root | [Tar and ZIP Archives](archives.md) |
| `import hash`, `crypto`, `compress`, `regex` | SHA-256/384/512, BLAKE3, HMAC, CRC32/xxHash64, CSPRNG, ChaCha20-Poly1305/AES-GCM, Ed25519, X25519, HKDF, Argon2id, gzip/zlib/deflate, linear-time `Regex` | [Hashing, Cryptography, Compression & Regex](security-and-text.md) |
| `import io`, `tls`, `http` | `ByteTransport`/`StreamConnector` (TCP, SOCKS5, HTTP `CONNECT`), sans-IO `rustls` TLS 1.3/1.2 & STARTTLS, `http` Client/Server/Middleware + H2/HPACK & H3/QPACK codecs | [Pluggable Transports, TLS & HTTP](tls-and-http.md) |
| `import sql`, `sqlite`, `postgres`, `mysql`, `redis` | Database-agnostic `SqlExecutor` across `SqlitePool`, `PostgresPool` (SCRAM-SHA-256 + STARTTLS), and `MySqlPool` (binary prepared statements), `execBatch`, synthesized `Decode` (`queryOneDecoded`/`queryAllDecoded`), plus RESP2/RESP3 `RedisPool` & `KvStore` | [Composable SQL & Redis](sql-and-redis.md) |
| `import log`, `trace` | Structured `Logger` + pluggable `LogSink`, W3C `traceparent` distributed tracing (`Tracer`, `SpanContext`, `MemorySpanExporter`) | [Structured Logging & Distributed Tracing](observability.md) |
| `import uri` | RFC 3986 `Uri`, `parse`, `parseReference`, `resolve`, `resolveHttp`, `isSameOrigin`, `queryPairs`/`queryParam`, `percentEncode`/`percentDecode`, `encodeQuery`, `normalizePath`, `parentPath`, `fileName`, `fileExtension`, `relativePath` | [URIs, Resolution & Paths (`uri`)](uri.md) |
| `import cli` | Declarative `Command`, `Flag`, `Opt`, `Arg`, `Matches`, `CliError`, `parseArgs`, `parseProcess`, `helpText` | [Command-Line Parsing (`cli`)](cli.md) |
| `import fmt` | `Alignment`, `padLeft`/`padRight`/`padCenter`, `truncate`, `column`, `bytes`, `durationMs`, `ratio`, `percent`, `intWithCommas`, `joinMapped`, `renderTable`, `terminalTable` | [Text Formatting & Tables (`fmt`)](fmt.md) |
| `import term` | `Color`, `Style`, `Span`, `Line`, `LineBuilder`, `Capabilities`, shorthand colors/weights, `badge`, `stripAnsi`, `visibleWidth`, `padVisibleRight`/`padVisibleLeft`, `rule`, `bar`, `progressBar` | [Terminal Styling & TUI Primitives (`term`)](term.md) |

## Value vs. Reference Semantics

Every type in the Finch Standard Library has clear, predictable ownership and aliasing semantics:

- **Value types (`struct`, `enum`, tuples, primitives, `String`, `Array<T>`, `Dictionary<K, V>`, `Set<T>`)** behave like independent copies on assignment and parameter passing. Receivers on struct and collection methods are immutable: transformations return a replacement value (for example, `items.appending(x)` or `config.copy(retries: 5)`).
- **Copy-on-write (CoW) buffers** back `String`, `Array<T>`, `Dictionary<K, V>`, and `Set<T>`. Copying a collection increments a reference count in O(1); mutation copies the backing buffer only when it is shared (or pinned by a foreign borrow). When a buffer is uniquely owned on the current task, updates mutate in place and lazily demote from atomic to non-atomic reference counts when safe.
- **Reference types (`class` and runtime handles)** have identity and are managed by automatic reference counting (ARC). An `actor` is shareable. A `class` derives `Send` when its fields are fixed and shareable. Runtime handles fall into two explicit groups:
  - **Task-local handles** (`Scope`, `Hasher`, `File`, `Reader`, and all `Cursor` implementations) cannot cross task boundaries.
  - **Thread-safe `Send` handles** (`Atomic<Int>`, `Mutex<T>` where `T: Send`, `Semaphore`, `Service<State>`, `Pool`, `Feeder<T>` where `T: Send`, `Cancellation`, `Socket`, `Listener`) are safe to share across green threads.

## `Send` and Isolation Contracts

Finch guarantees memory safety and data-race freedom in safe code through compile-time `Send` derivation (see [Task isolation and `move`](../isolation-and-sending.md) for the tutorial walkthrough):

- `Send` is **compiler-derived** and cannot be implemented manually (`impl Send for T` is rejected).
- Primitives, `String`, tuples of `Send` types, `struct`s and `enum`s whose stored fields are all `Send`, and `Array`/`Dictionary`/`Set`/`Optional`/`Result`/`Stream` of `Send` elements are automatically `Send`.
- `Service<State>` is **always `Send`** even when `State` is a task-local `class`, because `State` lives exclusively on the service's single owner task.
- Unrestricted closures `(A) -> B` are not `Send` at the type level; the compiler verifies task-crossing closures (`scope.spawn`, `par let`, `parMap`, `Service.call`, `parRace`) directly at call sites and through forwarding helpers.
- Moving a reference with `move` invalidates the original binding and its aliases. Independent copies of value types survive.

## Exit-Action (`onExit` and `Drop`) Safety Contracts

Cleanup code inside [`scoped { ... } onExit: { ... }`](prelude.md#scoped) and [`Drop.drop()`](prelude.md#drop) is statically checked by the compiler to be **bounded, infallible, and non-suspending** (see [Scoped cleanup, actors, mutexes, and streams](../actors-locks-and-cleanup.md) for guided examples):

- **Allowed inside `onExit` / `Drop.drop()`**: local value computation, `assert`, `precondition`, checked/saturating/clamping integer operations, `.stream()`, `Pool.limit()`, `Atomic` (`read`, `add`, `fetchAdd`), `Cancellation` (`cancel`, `isCancelled`), `Mutex.unlock()`, `Semaphore.release()`, `Socket.close()`, `Listener.close()`, `Listener.localPort()`, `File.close()`, and user functions whose transitive call graph is proven exit-safe.
- **Rejected inside `onExit` / `Drop.drop()`**: operations that park or suspend (`print`, `tasks.sleep`, `tasks.yieldNow`, `tasks.withTimeout`, `Mutex.read`/`update`/`withLock`, `sync.withLocks`, `Semaphore.acquire`/`withPermit`, `Service.call`, `.batched`, socket/file read/write/accept/connect), operations that spawn child tasks (`withScope`, `scope.spawn`, `scope.serve`, `tasks.withPool`, `streams.worklist`, `parRace`, `parMap`, `parMapOrdered`, `parReduce`, `parEach`, `streams.merge`, `.buffer`, `.latest`), and unaudited foreign calls.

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
  finch test -p my_pkg filter_name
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
