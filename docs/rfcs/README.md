# Finch RFCs

An RFC proposes a change and explains the choices. Each has a number, in the
order in which they were written, and its file `NNNN-short-name.md` never moves.
This page holds the state. **Open** RFCs wait for a decision or are being built.
**Closed** RFCs are decided. The next free number is **0052**.

The first 18 arrived together on 19 December 2026, so 0001 to 0018 follow the
alphabet. The numbers of [the questions](questions.md) are a separate series. The
[guide](../../guide/src/intro.md) describes how Finch behaves today, and it is
right where an old RFC differs.

## Open

| RFC | State | What it needs |
| --- | --- | --- |
| [0022 Sharing database connections between tasks](0022-shared-connections.md) | Implemented, except row streaming | The RFC below. [Before and after](0022-shared-connections.md#before-and-after-the-move) has the measurements. |
| [0023 Read SQL rows one at a time](0023-streaming-queries.md) | Built | Times on a quiet host. No question is open. |
| [0024 Letting a waiting task resume on another worker](0024-task-migration.md) | Paused | Put aside by Ryan on 23 December 2026. The unfinished work is saved. |
| [0025 What a timeout promises](0025-timeouts.md) | Being built | [Steps 1, 2, 4 and 6](0025-timeouts.md#plan) and the HTTP half of step 3 are done. The driver changes follow the row streaming. |
| [0027 Passing shared objects without waiting for other cores](0027-shared-object-calls.md) | Being built | The divided counter and borrowing are in. Wisp answers 14.5% more requests with 8 tasks. One question about closures is open. |
| [0028 Finding unreachable actors without slowing every task](0028-unreachable-actors.md) | Being built | Step 1, the divided counter, is on `main`. Step 2, a search that holds up no calls, is built and also frees groups of mutexes. |
| [0035 Dates, numbers and texts in the language of the reader](0035-localization.md) | Paused | Put aside by Ryan on 25 December 2026. Only stage 0 is built: the linker drops unused code. Its numbers, dates and money are now the RFC below. |
| [0039 Numbers, dates and money in the format of the reader](0039-locale-formats.md) | Paused | Put aside by Ryan on 25 December 2026, after he had accepted a first design. Revised on the same day after four reviews. He answered its questions 105 to 112 on 26 December and has not said to start. Stage 0, an adapter to measure, comes first. Money cannot be built on ICU4X 2.4.0 as it is. Nothing is built. |
| [0040 Exact decimals of a fixed size, and money that knows its currency](0040-decimal-and-money.md) | Implemented, except format codes, the money of a reader and database columns | `Decimal` (with `import decimal`) and the module `money` are on `main` since 25 December 2026. Literals were left out on the same day. The format codes `{x:.2f}` and `{x:,}` are not started. The money of a reader waits for the paused RFC above. Not checked on Linux x64. |
| [0041 Arithmetic operators for number types of the library](0041-operators-for-library-types.md) | Implemented, except the mixed forms | On `main` since 25 December 2026. Four standard traits give `+`, `-`, `*`, `/` and `%` to structs, as `Comparable` gives `<`. Mixed forms such as `wait * 3` wait for another look. Not checked on Linux x64. |
| [0043 Join arrays with `+` and grow them with `+=`](0043-array-operators.md) | Stage 1 implemented | On `main` since 26 December 2026. `+` and `+=` work for two arrays of one type. Building a chain at once is open. `appending(contentsOf:)` stays. |
| [0045 Smaller traits that compose](0045-smaller-traits.md) | Built | Accepted by Ryan on 26 December 2026. A few traits are split, five merged and six removed. All is done. |
| [0050 Tests that find what nobody thought of](0050-generated-tests.md) | Accepted | By Ryan on 27 December 2026. Property tests first, then `finch mutate`, and `finch fuzz` if the first two are used. Begins when each test has a process of its own (RFC 0047). Mutations get 55 kinds and an interface that is internal first and public later. |
| [0051 Show the code that no test runs](0051-untested-code.md) | Accepted | By Ryan on 27 December 2026. `finch test --coverage` lists the places that no test reaches, with `--changed`, `--deny-untested` and `--lcov`. On `main` since 28 December, with tests for what the lists of the library showed. Open: marks in `finch-lsp`. |

[All open questions on one page](questions.md), with a recommendation for each.

## Requested, without an RFC here yet

These came from `finch-wisps`, the first on 23 December 2026. The designs are in `crates/wisp/rfcs/` there.

| Request | Written down in | First step |
| --- | --- | --- |
| Send a value to a PostgreSQL `uuid` column without a cast. Today every text parameter is declared as `text`. | [Text parameters](../postgres-text-parameters.md) | After the row streaming, which changes the same driver. Test sending text without a type, and numbers with one. |

## Closed

All of these are implemented, except the ones under *Turned down*.

### Language

- [0001 Actors and caller-side `move` in Finch](0001-actors-and-sharing.md)
- [0002 Iterables and cursors in Finch](0002-cursors.md)
- [0004 Python-style f-strings for Finch](0004-f-strings.md)
- [0006 Floor division, modular arithmetic and saturation](0006-floor-division.md)
- [0008 Noncopyable types in Finch](0008-noncopyable-types.md)
- [0013 Who can call a Finch runtime builtin?](0013-runtime-builtins.md)
- [0018 Imports used only by inline tests](0018-test-only-imports.md)
- [0019 Storing closures that several tasks can call](0019-sendable-closures.md)
- [0020 Remove `"\(value)"` and keep f-strings](0020-one-string-interpolation.md)
- [0031 Defaults and constants that hold whole values](0031-declaration-values.md)
- [0032 Name the parts of an optional tuple in a condition](0032-tuple-conditions.md)
- [0033 Change a stored collection through a variable without a copy](0033-updates-through-a-variable.md), as a guide change and a lint
- [0034 Everything in a `*_tests.finch` file is test code](0034-test-files.md)
- [0046 A method of a library type changes its value in place](0046-library-updates-in-place.md)
- [0047 Shorter tests that say what went wrong](0047-test-support.md)

### Packages and programs

- [0036 Packages from elsewhere, and programs that ship as one file](0036-packages-and-shipping.md)
- [0042 Libraries are published with a git tag and chosen by version](0042-published-libraries.md)

### Standard library

- [0003 Reading and writing numbers in byte order](0003-endianness.md)
- [0005 Files, directories and filesystem operations in Finch](0005-files-and-directories.md)
- [0007 IP addresses, host names and DNS on green threads](0007-ip-and-dns.md)
- [0009 Taking paths apart and putting them back together](0009-paths.md)
- [0010 Running programs and pipelines in Finch](0010-processes.md)
- [0011 Random values, repeatable generators and sampling](0011-random.md)
- [0012 Ranges and lazy collection operations](0012-ranges.md)
- [0014 Filling the gaps in Finch’s standard library](0014-standard-library-gaps.md)
- [0015 Finding, slicing and transforming strings and arrays](0015-string-and-array-search.md)
- [0016 Converting strings, bytes and Unicode](0016-string-conversions.md)
- [0017 Colored spans and a line builder for term](0017-terminal-styling.md)
- [0021 Mark secrets in logs and traces](0021-log-privacy.md)
- [0029 A cache that loads each value once](0029-sync-cache.md)
- [0030 HTTP bodies in pieces](0030-http-bodies.md)
- [0037 Transactions inside transactions, and the causes of SQL errors](0037-sql-transactions-and-errors.md)
- [0038 Let a library ask a type for its fields](0038-field-lists.md)
- [0044 Collections with a purpose, beside small native ones](0044-collections.md)
- [0048 Listening to PostgreSQL and Redis](0048-pub-sub.md)
- [0049 Storing many rows at once](0049-bulk-rows.md)

### Turned down

- [0026 Values that a block must give back](0026-lent-values.md)
- [0032 Values where an optional is expected, without `.some`](0032-tuple-conditions.md#turned-down-values-without-some)

## Adding and closing an RFC

[How to write an RFC](AGENTS.md) has the steps, the structure and what each status means.
