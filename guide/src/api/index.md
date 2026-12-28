# Standard library API

Look up a type or function, or browse by topic. The [library guides](../stdlib/intro.md)
walk through complete tasks and explain how to choose between modules.

<!-- finch-api:index -->

## Language basics

- [`prelude`](prelude.md) — Use built-in types, traits and the five functions available in every file.
- [`strings`](strings.md) — Search and convert text, decode byte streams and parse numbers.
- [`fmt`](fmt.md) — Align columns, pad values and format quantities for display.
- [`regex`](regex.md) — Find patterns, inspect captures and replace matching text.
- [`collections`](collections.md) — Group, sort and transform collections or choose a deque, a priority queue, an ordered dictionary or one with a default.
- [`iter`](iter.md) — Advance a cursor and combine values across sequences.
- [`ranges`](ranges.md) — Build lazy views and consume only the items you need.

## Numbers and time

- [`math`](math.md) — Round numbers and use checked, saturating or modular arithmetic.
- [`bignum`](bignum.md) — Calculate with integers and decimals that exceed fixed widths.
- [`decimal`](decimal.md) — Calculate with exact decimal numbers of up to 28 digits.
- [`money`](money.md) — Calculate with amounts of money that know their currency.
- [`bits`](bits.md) — Count the set bits of a binary value.
- [`random`](random.md) — Pick, shuffle and sample with a seeded random source.
- [`uuid`](uuid.md) — Create, parse and format UUIDs.
- [`time`](time.md) — Represent durations and compare elapsed time.
- [`datetime`](datetime.md) — Read clocks and convert dates, timestamps and time zones.

## Concurrency and observability

- [`tasks`](tasks.md) — Run work with cancellation, time limits and worker quotas.
- [`sync`](sync.md) — Coordinate shared state, lock multiple values, cache slow answers and manage queues.
- [`streams`](streams.md) — Combine sources and feed a bounded worklist.
- [`log`](log.md) — Emit structured events with levels, attributes and custom sinks.
- [`trace`](trace.md) — Track an operation across tasks and propagate its span context.

## Tests


## Files and processes

- [`path`](path.md) — Join path components and inspect file names without touching the disk.
- [`fs`](fs.md) — Read, copy and move files or test against an in-memory filesystem.
- [`tempfile`](tempfile.md) — Create temporary files and directories with scoped cleanup.
- [`watch`](watch.md) — Observe changes to files and directories.
- [`process`](process.md) — Run programs, connect pipes and manage child processes.
- [`shlex`](shlex.md) — Split a command line into literal arguments and quote individual words.
- [`cli`](cli.md) — Declare options, parse arguments and print command help.
- [`term`](term.md) — Style spans, build terminal lines and measure their display width.

## Network and web

- [`io`](io.md) — Read and write through files, TCP and UDP sockets, and custom transports.
- [`ip`](ip.md) — Parse addresses, inspect networks and check prefix membership.
- [`dns`](dns.md) — Resolve host names and query records over UDP, TCP, TLS or HTTPS.
- [`uri`](uri.md) — Parse links, resolve relative references and read query parameters.
- [`tls`](tls.md) — Configure a secure transport and start a TLS session.
- [`http`](http.md) — Build requests, serve responses and stream HTTP bodies.
- [`websocket`](websocket.md) — Exchange text and binary messages over WebSockets.

## Data formats and memory

- [`json`](json.md) — Encode and decode typed values as JSON.
- [`codec`](codec.md) — Work with record readers, errors of your own formats, validation and partial updates.
- [`toml`](toml.md) — Read and write structured TOML documents.
- [`encoding`](encoding.md) — Convert hex, Base64, percent escapes and CSV records.
- [`asn1`](asn1.md) — Read and write ASN.1 values using DER.
- [`bytes`](bytes.md) — Pack structured binary records and read fields from buffers.
- [`endian`](endian.md) — Read and write numbers with an explicit byte order.
- [`mem`](mem.md) — Reuse buffers and manage sensitive bytes.
- [`hash`](hash.md) — Compute digests, checksums and message authentication codes.
- [`crypto`](crypto.md) — Use the standard library’s key, signature and encryption APIs.

## Archives and compression

- [`archive`](archive.md) — Extract entries with explicit path and resource limits.
- [`tar`](tar.md) — Read and write sequential tar archives.
- [`zip`](zip.md) — Find entries in a ZIP archive and write compressed files.
- [`compress`](compress.md) — Compress and decompress byte buffers.

## Databases

- [`connections`](connections.md) — Share connections between tasks and lend them from a pool.
- [`sql`](sql.md) — Bind parameters, decode rows and test queries with a mock executor.
- [`sqlite`](sqlite.md) — Use a local database, transactions and prepared statements.
- [`postgres`](postgres.md) — Connect to PostgreSQL and run queries through a connection pool.
- [`mysql`](mysql.md) — Execute prepared MySQL statements and read typed rows.
- [`redis`](redis.md) — Send commands, manage expirations and store keyed values.
- [`pubsub`](pubsub.md) — Listen to the channels of PostgreSQL and Redis through a pool.

## Tests

- [`testing`](testing.md) — End or skip a test with a reason, clean up after it, wait in it and stand in for what it calls.
