# Finch RFCs

An RFC proposes a change and explains the choices. **Open** RFCs wait for a
decision or are being built. **Closed** RFCs are decided. The
[guide](../../guide/src/intro.md) describes how Finch behaves today, and it is
right where an old RFC differs.

## Open

| RFC | State | What it needs |
| --- | --- | --- |
| [Sharing database connections between tasks](open/shared-connections.md) | Accepted in part | [Four decisions](open/shared-connections.md#decisions) |
| [Read SQL rows one at a time](open/streaming-queries.md) | Proposed | [Four decisions](open/streaming-queries.md#unresolved-questions). It builds on the shared connection. |
| [What a timeout promises](open/timeouts.md) | Proposed | [Five questions](open/timeouts.md#unresolved-questions) |
| [Letting a waiting task resume on another worker](open/task-migration.md) | Partly accepted | A test mode is being built, off by default. [Whether it becomes the default](open/task-migration.md#unresolved-questions) is open. |
| [Finding unreachable actors without slowing every task](open/unreachable-actors.md) | Accepted in part | The counter is divided right after the shared connections. Then the search stops holding up calls. That design waits for a review and has [three questions](open/unreachable-actors.md#unresolved-questions). |
| [Passing shared objects without waiting for other cores](open/shared-object-calls.md) | Accepted in part | [Four questions](open/shared-object-calls.md#unresolved-questions) about borrowing. They wait for the repair. |

[All open questions on one page](questions.md), with a recommendation for each.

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

## Adding and closing an RFC

Write a new RFC in `open/` and add a row above. Start it with `# RFC — Title`
and a **Status** line. When the change is implemented, or the proposal is
turned down, update the status, move the file to `closed/` and correct the
links to it.

### Turned down

- [Values that a block must give back](closed/lent-values.md)
