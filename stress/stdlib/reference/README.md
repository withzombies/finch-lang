# Standard library tests from other projects

The 56 importable modules and the prelude each have three test groups
inspired by three different projects. `sync` has three more for its cache,
`testing` three more for updates in place, and `http` has seven more for forms
with files and for ranges. The 186 groups draw on 81 upstream repositories. The tables follow the [API index](../../../guide/src/api/index.md).
Open a module to see its Finch assertions and the exact upstream test
file, revision and line above each `@Test`. The projects in a row appear
in test order.

We chose active, unarchived projects with tests for the same operation.
The Finch tests use original programs and inputs. Where the contracts
differ, the assertion follows Finch. For example, the .NET tar tests
exercise overwrite options. Finch requires a new destination, so
[the corresponding test](archive.finch) checks that extraction leaves
an existing directory unchanged.

## Run the tests

From the repository root, use the workspace test to check coverage, compile
the standalone clients and run the in-module tests.

```sh
cargo test --locked -p finchc --test stdlib_native_exec
```

To try a single module, build a matching compiler and runtime first.
Here are the commands for [math](math.finch)
and [PostgreSQL](../../../stdlib/postgres/reference_tests.finch).

```sh
cargo build --release --locked -p finchc -p finch-rt
target/release/finchc test stress/stdlib/reference/math.finch --release --no-cache \
  --runtime-lib "$PWD/target/release/libfinch_rt.a"
target/release/finchc test stdlib/postgres --release --no-cache \
  --runtime-lib "$PWD/target/release/libfinch_rt.a"
```

Most cases import public APIs as a single-file client. MySQL, PostgreSQL,
TLS and WebSocket tests live beside their protocol helpers under `stdlib/`.
WebSocket tests use a local loopback listener.
The reference tests do not need credentials, an external service or a
download of the upstream suites. The [differential tests](../../README.md#standard-library-reference-checks)
also compare generated inputs against independent implementations.

## Adding a module

1. Add `<module>.finch` here. If a test needs a private protocol helper,
   use `stdlib/<module>/reference_tests.finch` and register it in
   [the source manifest](../../../crates/finch-sema/src/module_loader/standard_sources.rs).
2. Choose three maintained projects that exercise related behavior.
   Give each case its own `@Test` function. Put its GitHub permalink
   in a `//` comment directly above the test, with the full commit ID
   and `#L` line number. Explain any difference in the expected result.
3. Add a row below and run the workspace test. The coverage check uses the
   compiler's import registry. It also checks the native `json` module
   and adds the prelude explicitly.

## Language basics

| Finch tests | Upstream projects | What the tests cover |
| --- | --- | --- |
| [`prelude`](prelude.finch) | Rust, Swift, .NET | Optional short-circuiting, result transforms, narrowing |
| [`strings`](strings.finch) | Go, CPython, Rust | Cuts at the ends, exact matching, incomplete UTF-8 |
| [`fmt`](fmt.finch) | CPython, Rust, Go | Unicode fill, odd center padding, truncation |
| [`regex`](regex.finch) | Rust regex, CPython, Go | UTF-8 offsets, absent captures, limited splits |
| [`collections`](collections.finch) | CPython, Go, Swift Algorithms, Rust | Search boundaries, chunk snapshots, stable grouping, merging with a rule, order by key, bounded history, wrapped deques |
| [`iter`](iter.finch) | CPython, Rust, Swift Algorithms | Combination order, zip consumption, lazy chaining |
| [`ranges`](ranges.finch) | Swift Algorithms, range-v3, Rust | Whole windows, partial chunks, stepping a live iterator |

## Numbers and time

| Finch tests | Upstream projects | What the tests cover |
| --- | --- | --- |
| [`math`](math.finch) | CPython, Go, .NET | Absolute tolerance, unordered NaNs, signed zeros |
| [`bignum`](bignum.finch) | Go, num-bigint, CPython | Remainder signs, exact multiples, equivalent decimal keys |
| [`decimal`](decimal.finch) | rust-decimal, shopspring/decimal, CPython | Sums of two scales, ties to the even digit, equal keys of two scales |
| [`money`](money.finch) | Money for PHP, Joda-Money, Dinero.js | Shares that add up, two currencies, the odd cent |
| [`bits`](bits.finch) | Go, CPython, .NET | Runs of bits, powers of two, complementary masks |
| [`random`](random.finch) | Go, CPython, rand | Shuffle state, sampling by position, uneven populations |
| [`uuid`](uuid.finch) | Swift Foundation, uuid-rs, CPython | Case normalization, version bits, network byte order |
| [`time`](time.finch) | Go, Rust, .NET | Integer precision, clamping, carrying units |
| [`datetime`](datetime.finch) | CPython, Chrono, Go | ISO week years, leap centuries, times before the epoch |

## Concurrency and observability

| Finch tests | Upstream projects | What the tests cover |
| --- | --- | --- |
| [`tasks`](tasks.finch) | CPython, Tokio, Kotlin coroutines | Nested failures, task context, retry limits |
| [`sync`](sync.finch) | Go, CPython, Tokio, Caffeine, moka, quick_cache | Snapshot isolation, full queues, reentrant one-time calls, cached values during a reload and after a cancelled or failed load |
| [`streams`](streams.finch) | Tokio, Kotlin coroutines, RxJava | Empty inputs, unequal zip lengths, early termination |
| [`log`](log.finch) | Go, CPython, zap | Sibling attributes, log levels, independent sinks |
| [`trace`](trace.finch) | OpenTelemetry Go, OpenTelemetry Python, tracing | Flags and IDs, event snapshots, restoring parent spans |

## Tests

| Finch tests | Upstream projects | What the tests cover |
| --- | --- | --- |

## Files and processes

| Finch tests | Upstream projects | What the tests cover |
| --- | --- | --- |
| [`path`](path.finch) | Go, CPython, Rust | Root boundaries, relative paths, file extensions |
| [`fs`](fs.finch) | Go, CPython, .NET | Replacement, recursive copies, file and directory conflicts |
| [`tempfile`](tempfile.finch) | Go, CPython, tempfile | Unique names, repeated cleanup, persistence |
| [`testing`](testing.finch) | Swift Testing, Testify, pytest, Go, Rust, immer | Reading a required value once, a `Result` without an error, a failure in place of a value, new storage, the only owner, updates of a value that is given away |
| [`watch`](watch.finch) | fsnotify, notify, watchdog | Closed subscriptions, rename flags, pending events |
| [`process`](process.finch) | Go, CPython, Rust | Binary stdin, stderr and exit status, embedded NULs |
| [`shlex`](shlex.finch) | CPython, Ruby, mvdan/sh | Empty words, quote error offsets, literal arguments |
| [`cli`](cli.finch) | Go, CPython, clap | End of options, negative values, explicit empty arguments |
| [`term`](term.finch) | Ratatui, Rich, Node.js | Span widths, wide characters, stripping color codes |

## Network and web

| Finch tests | Upstream projects | What the tests cover |
| --- | --- | --- |
| [`io`](io.finch) | Go, CPython, Tokio | Exact limits, draining a closed writer, split line endings |
| [`ip`](ip.finch) | CPython, Go, Rust | Mapped IPv6, partial-byte prefixes, zero compression |
| [`dns`](dns.finch) | miekg/dns, dnspython, Hickory DNS | Compressed names, record boundaries, absolute names |
| [`uri`](uri.finch) | CPython, Go, rust-url | Blank query fields, encoded slashes, query inheritance |
| [`tls`](../../../stdlib/tls/reference_tests.finch) | CPython, rustls, Go | Protocol preference, split records, final data before shutdown |
| [`http`](http.finch) | Go, HTTPX, OkHttp | Header replacement, separate cookies, empty field values |
| [`http`](http.finch), forms | Go, Werkzeug, python-multipart | Forms that break off, line ends at the edges of a value, boundaries inside a line, a line feed alone in a header |
| [`http`](http.finch), ranges | Go, nginx, tower-http | Ranges at and past the end of a file, a download that goes on with the same version only |
| [`websocket`](../../../stdlib/websocket/reference_tests.finch) | websockets, ws, OkHttp | Split UTF-8, frame size budgets, interleaved control frames |

## Data formats and memory

| Finch tests | Upstream projects | What the tests cover |
| --- | --- | --- |
| [`json`](json.finch) | CPython, serde_json, Go | ASCII digits, incomplete numbers, null arrays and elements |
| [`codec`](codec.finch) | Serde, Go, Swift Foundation | Missing fields, explicit empty values, nested array order |
| [`toml`](toml.finch) | CPython, go-toml, toml-rs | Numeric syntax, multiline quotes, literal dotted keys |
| [`encoding`](encoding.finch) | Go, CPython, rust-base64 | Invalid Base64 digits, empty CSV cells, padding |
| [`asn1`](asn1.finch) | Go, pyasn1, RustCrypto DER | DER booleans, length boundaries, integer signs |
| [`bytes`](bytes.finch) | Go, CPython, Rust bytes | Varint boundaries, padding, short reads |
| [`endian`](endian.finch) | Go, CPython, .NET | In-place writes, unaligned floats, single-bit byte swaps |
| [`mem`](mem.finch) | Go, tokio-rs/slab, .NET | Constant-time comparison, removed keys, buffer reuse |
| [`hash`](hash.finch) | CPython, Go, .NET | Chunked SHA-256, empty CRC updates, xxHash stripe boundaries |
| [`crypto`](crypto.finch) | Go, cryptography, Node.js | Public key import, empty associated data, binary metadata |

## Archives and compression

| Finch tests | Upstream projects | What the tests cover |
| --- | --- | --- |
| [`archive`](archive.finch) | CPython, tar-rs, .NET | Tree extraction, duplicate entries, existing destinations |
| [`tar`](tar.finch) | Go, tar-rs, CPython | USTAR field limits, skipped padding, empty archives |
| [`zip`](zip.finch) | Go, zip2, CPython | Compressed directories, distinct UTF-8 names, per-file compression |
| [`compress`](compress.finch) | CPython, Go, flate2 | Empty gzip members, trailer validation, resumed reads |

## Databases

| Finch tests | Upstream projects | What the tests cover |
| --- | --- | --- |
| [`connections`](connections.finch) | Go, bb8, deadpool | Maximum age, broken connections, waiters of a closed pool |
| URLs of [`postgres`](../../../stdlib/postgres/url_tests.finch), [`mysql`](../../../stdlib/mysql/url_tests.finch) and [`redis`](../../../stdlib/redis/url_tests.finch), with [their parser](../../../stdlib/connections/url_tests.finch) | PostgreSQL, node-postgres, pgx, SQLx, go-redis, redis-py | Escapes, IPv6, defaults, TLS modes, refused parts |
| [`sql`](sql.finch) | Go, CPython, rusqlite | Nullable blobs, repeated labels, wide rows |
| [`sqlite`](sqlite.finch) | CPython, SQLx, better-sqlite3 | Rollback snapshots, empty blobs, partial rollback |
| [`postgres`](../../../stdlib/postgres/reference_tests.finch) | pgx, node-postgres, Psycopg | Bind lengths, empty result metadata, both `bytea` formats |
| [`postgres` replies](../../../stdlib/postgres/damage_tests.finch) and [logins](../../../stdlib/postgres/scram_tests.finch) | pgx, node-postgres, SQLx | Cut and late messages, COPY, SCRAM answers, skipped login steps |
| `insertRows` of [`sql`](../../../stdlib/sql/insert_rows_tests.finch) and [`postgres`](../../../stdlib/postgres/copy_tests.finch), with [every database](../../databases/src/inserted.finch) | pgx, Psycopg, PostgreSQL | Quoted names, escapes, a source that fails, notices during `COPY`, cut messages |
| [PostgreSQL values](../../databases/src/postgres_values.finch) and [sessions](../../databases/src/postgres_session.finch) | pgx, rust-postgres, asyncpg, SQLx | Limits of every type, changed tables, notices, several statements |
| [`mysql`](../../../stdlib/mysql/reference_tests.finch) | go-sql-driver/mysql, mysql2, PyMySQL | Length prefixes, generated IDs, buffered rows |
| `mysql`: [logins](../../../stdlib/mysql/login_tests.finch), [replies](../../../stdlib/mysql/peer_tests.finch), [lengths](../../../stdlib/mysql/length_tests.finch), [failures](../../../stdlib/mysql/failure_tests.finch) and the `mysql_*.finch` [server checks](../../databases/src) | go-sql-driver/mysql, mysql2, mysql_async, PyMySQL, SQLx | Known proofs, hostile servers, packet numbers, lengths at their limits, changing parameter types, limits of a session |
| [`redis`](redis.finch) | go-redis, redis-rs, redis-py | Consecutive bulk strings, partial nested replies, expiration |
| [`pubsub`](pubsub.finch) | pgxlisten, go-redis, redis-py | Stored rows before new messages, a lost connection, coming back |
| [`redis` frames](../../../stdlib/redis/wire_tests.finch) and [exchanges](../../../stdlib/redis/exchange_tests.finch) | go-redis, redis-rs, redis-py | Broken frames, random pieces, logins, lost pipelines. [Servers](../../databases/src/redis_commands.finch) answer the rest |
