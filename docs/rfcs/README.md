# Finch RFCs

An RFC proposes a change and explains the choices. **Open** RFCs wait for a
decision or are being built. **Closed** RFCs are decided. The
[guide](../../guide/src/intro.md) describes how Finch behaves today, and it is
right where an old RFC differs.

## Open

| RFC | State | What it needs |
| --- | --- | --- |
| [Sharing database connections between tasks](open/shared-connections.md) | Implemented, except row streaming | The RFC below. [Before and after](open/shared-connections.md#before-and-after-the-move) has the measurements. |
| [Read SQL rows one at a time](open/streaming-queries.md) | Being built | [One question](open/streaming-queries.md#unresolved-questions) is checked first. |
| [What a timeout promises](open/timeouts.md) | Being built | [Steps 1 and 2](open/timeouts.md#plan) first. The driver changes follow the row streaming. |
| [Letting a waiting task resume on another worker](open/task-migration.md) | Partly accepted | A test mode is being built, off by default. [Whether it becomes the default](open/task-migration.md#unresolved-questions) is open. |
| [Finding unreachable actors without slowing every task](open/unreachable-actors.md) | Being built | Step 1, the divided counter, lands next. Step 2, a search that holds up no calls, has started. |
| [Passing shared objects without waiting for other cores](open/shared-object-calls.md) | Accepted in part | The repair lands next, then a prototype of borrowing. It stays if Wisp gains at least 10% on a quiet machine. |

[All open questions on one page](questions.md), with a recommendation for each.

## Requested, without an RFC here yet

These came from `finch-wisps` on 23 December 2026. RFCs for the first two are being
written here, and neither is accepted. The designs are in `crates/wisp/rfcs/` there.

| Request | Written down in | First step |
| --- | --- | --- |
| Read a request body in pieces, with a limit for each route, and `http.MultipartReader` | `0002-uploads.md` | Try what browsers show if the answer comes before the body has arrived. Then one RFC, together with sending large replies in pieces. |
| `sync.Cache`: bounded, values end after a time, one load for each key | `0004-cache.md` | Measure `ConcurrentMap` again with the divided counter, then an RFC |
| Send a value to a PostgreSQL `uuid` column without a cast. Today every text parameter is declared as `text`. | A message, with four statements and their errors | After the row streaming, which changes the same driver. Compare declaring no type, so that the server infers it, with a type for each value. |
| A JSON error that says where the value was, such as `["address", "zip"]` | `0003-validation.md`, and issue 14 | Being built |
| The bounds of a `ClosedRange` | `0003-validation.md` | Being built, no RFC needed |

## Closed

All of these are implemented, except the ones under *Turned down*.

### Language

- [Actors and caller-side `move` in Finch](closed/actors-and-sharing.md)
- [Storing closures that several tasks can call](closed/sendable-closures.md)
- [Noncopyable types in Finch](closed/noncopyable-types.md)
- [Iterables and cursors in Finch](closed/cursors.md)
- [Python-style f-strings for Finch](closed/f-strings.md)
- [Remove `"\(value)"` and keep f-strings](closed/one-string-interpolation.md)
- [Floor division, modular arithmetic and saturation](closed/floor-division.md)
- [Imports used only by inline tests](closed/test-only-imports.md)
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

### Turned down

- [Values that a block must give back](closed/lent-values.md)

## Adding and closing an RFC

[How to write an RFC](AGENTS.md) has the steps, the structure and what each status means.
