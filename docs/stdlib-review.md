# Finch standard library review

A MySQL row containing **1.5 and 7** came back as an empty string and zero.
The prepared-statement decoder treated the first byte of a `FLOAT` as a
string length. That put the next column at the wrong byte. It now reads
exactly four bytes and widens the result to `Float64`. The
[packet test](../stdlib/mysql/packet_tests.finch) checks both columns and
tries a truncated float.

Nine parallel reviews covered ease of use, readability and maintenance,
three per topic. Follow-up passes checked fixes against other callers and
related libraries. This report compares `ace0d76` with `1ccc352`.

## What changed for callers

- **Optional arguments leave room for required ones.** Given
  `relocate [source] <destination>`, the parser used to consume `there` as
  the source and report a missing destination. Now `relocate there` uses
  `.` for the source and `there` for the destination. The [CLI tests](../stdlib/cli/cli_tests.finch)
  mix flags, defaults and required arguments.
- **An open cursor keeps its position.** Read `0` with `nextStep()`, break
  out of a loop after `1`, then call `next()`. The answer is `2`. After the
  first end-of-input signal, another read leaves the producer alone. The
  [iterator tests](../stdlib/iter/pull_tests.finch) count the calls.
- **Limits come from the type.** Use `Int.max` or `UInt64.max` in place of
  a copied decimal literal. The [JSON tests](../stdlib/codec/codecs_tests.finch)
  round-trip `UInt64.max` inside a record and reject `256` inside its
  `[UInt8]` field. [Redis](../stdlib/redis/resp_tests.finch) accepts
  `Int.min` as a reply value and rejects it as a buffer offset.

## Reading the implementation

All 194 `.finch` files under `stdlib/` outside `*_tests.finch` now include a
runnable example near the top. Field and enum comments explain details such
as the order of the two counts in [`invalidSampleCount`](../stdlib/random/random.finch)
and whether a [text error](../stdlib/core/text_encoding.finch) counts bytes
or UTF-16 units.

In [`bytes.pack`](../stdlib/bytes/pack.finch), three checks for
`tok.code == 120` became a single mapping from `"x"` to `.padding` and its
width. [Pack tests](../stdlib/bytes/pack_tests.finch) exercise every format
code. Applications that need a code point can use `strings.ord` and
`strings.chr`. The [string tests](../stdlib/core/strings_tests.finch)
show why `ord("é")` succeeds and `ord("e\u{301}")` returns `nil`. The latter
contains two Unicode scalars.

The [unused-import diagnostic](../crates/finch-lint/tests/lint_rules.rs)
checks the file that declares an import, including `@Test import`. For
example, the [decimal tests](../stdlib/bignum/decimal_tests.finch) now declare
their own JSON dependency. A comment mentioning `json` does not count as a use.

## Fixing a rule once

**Decimal conversion.** SQL and Redis used 15 significant digits, which
could turn `1.0000000000000002` into `1`. Both now reparse the compact
spelling and use 17 digits when needed. They share `strings.parseFloat64`
with TOML for finite decimals. The [SQL](../stdlib/sql/query_tests.finch),
[Redis](../stdlib/redis/resp_tests.finch) and [TOML](../stdlib/toml/literals_tests.finch)
tests check bit patterns down to `5e-324`. Each format still controls its
syntax. SQL accepts surrounding whitespace. Redis rejects it and its
[writer](../stdlib/redis/numbers.finch) spells both signed zeros `0`.

**Filesystem behavior.** `MemFs` and `OsFs` inherit seven operations from
[`FileSystem`](../stdlib/fs/filesystem.finch), including `readString` and
`isDir`. The [same tests](../stdlib/fs/root_tests.finch) check that a file
token stays valid through append, truncation and copying over the file.
Atomic replacement changes the token, so an old token cannot delete the new file.
[Editor tests](../crates/finch-lsp/tests/lsp_features_comprehensive.rs)
check navigation to the default method on both concrete and generic receivers.

**Networking.** Buffered and streaming HTTP/1 requests now share the
[redirect rules](../stdlib/http/client_tests.finch). A change of scheme,
host or effective port strips `Authorization` and `Cookie`. A 303 redirect
from POST to GET clears the body and its framing headers. The
[loopback test](../stdlib/http/server_tests.finch) checks what arrives at
two listeners on different ports. The [socket example](../guide/src/stdlib/io.md)
shows the difference at end of input. After a final unterminated line,
`read(maxBytes:)` returns empty bytes and `readLine()` reports `.closed`.

**Database failures.** A malformed row could leave the next query reading
the previous reply. [MySQL](../stdlib/mysql/packet_tests.finch) consumes
the rest of the result after a cell error. [PostgreSQL](../stdlib/postgres/query_tests.finch)
rejects a mismatched field count and reads through `ReadyForQuery`. Both tests
verify the following update reports three affected rows. [SQLite](../stdlib/sqlite/sqlite_tests.finch)
rejects a second statement before the first can change the database.
Use `execBatch` for an intentional batch.

## Checks and limits

Running `finchc lint` with `--deny-warnings` on the first listed file of each
[module with Finch source](../crates/finch-sema/src/module_loader/standard_sources.rs)
passed for all 50 modules. Running `finchc doctest guide/src/api --run`
on the generated reference passed 196 examples across 53 pages.

The database regressions use in-memory peers or SQLite in memory. They
leave live-server interoperability and performance under load unmeasured.
