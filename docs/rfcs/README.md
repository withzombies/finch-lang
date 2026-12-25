# Finch RFCs

An RFC proposes a change and explains the choices. **Open** RFCs wait for a
decision or are being built. **Closed** RFCs are decided. The
[guide](../../guide/src/intro.md) describes how Finch behaves today, and it is
right where an old RFC differs.

## Open

| RFC | State | What it needs |
| --- | --- | --- |
| [Sharing database connections between tasks](open/shared-connections.md) | Implemented, except row streaming | The RFC below. [Before and after](open/shared-connections.md#before-and-after-the-move) has the measurements. |
| [Read SQL rows one at a time](open/streaming-queries.md) | Built | Times on a quiet host. No question is open. |
| [What a timeout promises](open/timeouts.md) | Being built | [Steps 1, 2, 4 and 6](open/timeouts.md#plan) and the HTTP half of step 3 are done. The driver changes follow the row streaming. |
| [Letting a waiting task resume on another worker](open/task-migration.md) | Paused | Put aside by Ryan on 23 December 2026. The unfinished work is saved. |
| [Finding unreachable actors without slowing every task](open/unreachable-actors.md) | Being built | Step 1, the divided counter, is on `main`. Step 2, a search that holds up no calls, is built and also frees groups of mutexes. |
| [Passing shared objects without waiting for other cores](open/shared-object-calls.md) | Being built | The divided counter and borrowing are in. Wisp answers 14.5% more requests with 8 tasks. One question about closures is open. |
| [Dates, numbers and texts in the language of the reader](open/localization.md) | Paused | Put aside by Ryan on 25 December 2026. Only stage 0 is built: the linker drops unused code. Its numbers, dates and money are now the RFC below. |
| [Arithmetic operators for number types of the library](open/operators-for-library-types.md) | Implemented, except the mixed forms | On `main` since 25 December 2026. Four standard traits give `+`, `-`, `*`, `/` and `%` to structs, as `Comparable` gives `<`. Mixed forms such as `wait * 3` wait for another look. Not checked on Linux x64. |
| [Numbers, dates and money in the format of the reader](open/locale-formats.md) | Paused | Put aside by Ryan on 25 December 2026, after he had accepted the design: it should rest before it is built. A module `intl` around ICU4X, without translated texts. Nothing is built. |
| [Exact decimals of a fixed size, and money that knows its currency](open/decimal-and-money.md) | Implemented, except format codes, the money of a reader and database columns | `Decimal` (with `import decimal`) and the module `money` are on `main` since 25 December 2026. Literals were left out on the same day. The format codes `{x:.2f}` and `{x:,}` are not started. The money of a reader waits for the paused RFC above. Not checked on Linux x64. |

[All open questions on one page](questions.md), with a recommendation for each.

## Requested, without an RFC here yet

These came from `finch-wisps`, the first on 23 December 2026. The designs are in `crates/wisp/rfcs/` there.

| Request | Written down in | First step |
| --- | --- | --- |
| Send a value to a PostgreSQL `uuid` column without a cast. Today every text parameter is declared as `text`. | [Text parameters](../postgres-text-parameters.md) | After the row streaming, which changes the same driver. Test sending text without a type, and numbers with one. |

## Closed

All of these are implemented, except the ones under *Turned down*.

### Language

- [Actors and caller-side `move` in Finch](closed/actors-and-sharing.md)
- [Storing closures that several tasks can call](closed/sendable-closures.md)
- [Noncopyable types in Finch](closed/noncopyable-types.md)
- [Iterables and cursors in Finch](closed/cursors.md)
- [Python-style f-strings for Finch](closed/f-strings.md)
- [Remove `"\(value)"` and keep f-strings](closed/one-string-interpolation.md)
- [Name the parts of an optional tuple in a condition](closed/tuple-conditions.md)
- [Floor division, modular arithmetic and saturation](closed/floor-division.md)
- [Imports used only by inline tests](closed/test-only-imports.md)
- [Defaults and constants that hold whole values](closed/declaration-values.md)
- [Change a stored collection through a variable without a copy](closed/updates-through-a-variable.md), as a guide change and a lint
- [Everything in a `*_tests.finch` file is test code](closed/test-files.md)
- [Who can call a Finch runtime builtin?](closed/runtime-builtins.md)

### Packages and programs

- [Packages from elsewhere, and programs that ship as one file](closed/packages-and-shipping.md)

### Standard library

- [Filling the gaps in Finch’s standard library](closed/standard-library-gaps.md)
- [Finding, slicing and transforming strings and arrays](closed/string-and-array-search.md)
- [Converting strings, bytes and Unicode](closed/string-conversions.md)
- [Ranges and lazy collection operations](closed/ranges.md)
- [Random values, repeatable generators and sampling](closed/random.md)
- [Reading and writing numbers in byte order](closed/endianness.md)
- [Taking paths apart and putting them back together](closed/paths.md)
- [Files, directories and filesystem operations in Finch](closed/files-and-directories.md)
- [Running programs and pipelines in Finch](closed/processes.md)
- [IP addresses, host names and DNS on green threads](closed/ip-and-dns.md)
- [Colored spans and a line builder for term](closed/terminal-styling.md)
- [Let a library ask a type for its fields](closed/field-lists.md)
- [Mark secrets in logs and traces](closed/log-privacy.md)
- [A cache that loads each value once](closed/sync-cache.md)
- [HTTP bodies in pieces](closed/http-bodies.md)
- [Transactions inside transactions, and the causes of SQL errors](closed/sql-transactions-and-errors.md)

### Turned down

- [Values that a block must give back](closed/lent-values.md)
- [Values where an optional is expected, without `.some`](closed/tuple-conditions.md#turned-down-values-without-some)

## Adding and closing an RFC

[How to write an RFC](AGENTS.md) has the steps, the structure and what each status means.
