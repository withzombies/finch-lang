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
| [Defaults and constants that hold whole values](open/declaration-values.md) | Being built | Accepted on 24 December 2026. Defaults and `static let` first, then one object for each large constant. |
| [Dates, numbers and texts in the language of the reader](open/localization.md) | Stage 0 accepted and built | Questions 78 and 80 to 85. A module `intl` and a command `finch texts`, from Wisps. Built: the linker drops unused code. |

[All open questions on one page](questions.md), with a recommendation for each.

## Requested, without an RFC here yet

These came from `finch-wisps`, the first on 23 December 2026. The designs are in `crates/wisp/rfcs/` there.

| Request | Written down in | First step |
| --- | --- | --- |
| Send a value to a PostgreSQL `uuid` column without a cast. Today every text parameter is declared as `text`. | [Text parameters](../postgres-text-parameters.md) | After the row streaming, which changes the same driver. Test sending text without a type, and numbers with one. |
| Transactions inside transactions, errors that say "try again", and which constraint refused a row. Requested on 24 December 2026. | `crates/wisp_orm/rfcs/0004-transactions-and-errors.md` in `finch-wisps` | Ryan's decision. The repair of savepoints comes first and prepares it. |
| Packages from a git repository by exact commit, and files inside a program. Requested on 24 December 2026. | `crates/wisp_cli/rfcs/0001-packages-and-shipping.md` in `finch-wisps` | Ryan's decision. The two parts are independent. |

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
- [Change a stored collection through a variable without a copy](closed/updates-through-a-variable.md), as a guide change and a lint
- [Everything in a `*_tests.finch` file is test code](closed/test-files.md)
- [Who can call a Finch runtime builtin?](closed/runtime-builtins.md)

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
- [Mark secrets in logs and traces](closed/log-privacy.md)
- [A cache that loads each value once](closed/sync-cache.md)
- [HTTP bodies in pieces](closed/http-bodies.md)

### Turned down

- [Values that a block must give back](closed/lent-values.md)
- [Values where an optional is expected, without `.some`](closed/tuple-conditions.md#turned-down-values-without-some)

## Adding and closing an RFC

[How to write an RFC](AGENTS.md) has the steps, the structure and what each status means.
