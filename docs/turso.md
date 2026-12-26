# Turso instead of SQLite?

**Status:** Decided on 25 December 2026. Finch keeps SQLite. These notes say what we
measured with [Turso](https://github.com/tursodatabase/turso) 0.8.4, a rewrite of SQLite
in Rust, and what would have to change before we look again. The prototype is deleted.

## Why we looked

SQLite works on the thread that calls it. While it computes or waits for the disk, the
other tasks of that worker wait too, so our driver moves long statements to another thread.
Turso reports that it waits for the disk or for a lock, and the task can sleep meanwhile.

## Why we keep SQLite

- **It is not faster where it matters.** An application on a real disk ran at the same speed.
- **It uses more memory**, about 1.5 to 2 times in the same application.
- **It changes data without an error.** Text that is not UTF-8 comes back with replacement
  characters. Our driver refuses it, and the bytes stay readable.
- **Parts of SQL are missing**, see below.
- **It needs a patch and an adapter** to fit our tasks.

Compatibility for existing users was no argument, because Finch has none yet.

## Speed

### An application on a real disk

Folio, an editor for shared documents, with its own load test. Linux arm64, btrfs, where a
commit takes about 7 ms. Turso ran once with each load, SQLite twice.

| | SQLite | Turso |
| --- | --- | --- |
| Edits per second, 8 documents | 125 | 124 |
| Edits per second, 40 documents | 138 | 136 |
| CPU time for each edit, 8 / 40 documents | 1.33 / 1.21 ms | 1.34 / 1.22 ms |
| Memory of the server | 61-95 MB | 107-146 MB |

### The engines alone, from Rust

macOS arm64, medians of three runs, microseconds. SQLite 3.54.1, `synchronous=NORMAL`
unless noted. MVCC is Turso's mode for several writers at once.

| Work | SQLite | Turso, WAL | Turso, MVCC |
| --- | --- | --- | --- |
| Read one row by key | 1.13 | 0.71 | 1.69 |
| Read 100 rows through an index | 21 | 38 | 117 |
| Scan 100,000 rows | 1,967 | 2,608 | 11,680 |
| Group rows | 16,042 | 10,831 | 20,283 |
| Transaction with 10 appends | 22 | 56 | 6,290 |
| Transaction with 10 upserts | 6.3 | 19 | 39 |
| Bulk insert, each row | 0.72 | 1.80 | 7.33 |
| 8 writers | 6.5 | 8.4 | 60 |
| 8 writers, `synchronous=FULL` | 81 | 78 | 8.3 |
| Peak memory | 32 MB | 58 MB | 239 MB |

MVCC is about ten times faster when many writers wait for the disk, and slower at
everything else here. With `synchronous=OFF` Turso did not empty its log and slowed down.

### Behind Finch's SQL interface

macOS arm64. The machine was not quiet, so read these as rough.

| Work | SQLite | Turso |
| --- | --- | --- |
| Read one row | 9.0 us | 6.8 us |
| 20,000 reads by 100 tasks | 111 ms | 94 ms |
| 1,000 transactions by 100 tasks | 39 ms | 57 ms |
| One write, no other task | 14 us | 44 us |
| One write beside 100 tasks | 62 us | 94 us |

## Does it fit our tasks?

Partly.

- **Waiting works.** A step ends when it needs the disk or a lock, and gives a waker.
  Commit, sync and checkpoint are states that can wait. A large write goes to the log in
  pieces while it runs.
- **Computing does not.** One step took up to 746 ms. A few lines at the check after every
  256 instructions made it return there, with the same answers in the same time. The final
  sort is one instruction and still took 19.5 ms for a million rows.
- **The disk still blocks on macOS.** Only the io_uring backend of Linux does not.
  `Builder::with_io_impl` accepts an implementation of our own. The prototype ran each sync,
  and each read of a page that was not in memory, on another thread.
- With that, 2,000 reads from a cold btrfs disk took 71-90 ms, against 105-221 ms with
  SQLite. Other tasks were 1 ms late instead of 6-7 ms. The host was not quiet.
- It has no incremental reads or writes of a blob.

## What differs from SQLite

The prototype passed 100 of the 136 tests of `stdlib/sqlite`. The rest are gaps of Turso,
faults of our adapter and other error texts. We did not examine each one.

| Missing or different in 0.8.4 | What happens |
| --- | --- |
| Text that is not UTF-8 | Changed without an error |
| An endless recursive query, read row by row | Gives no first rows and hangs |
| Stored generated columns | Refused |
| Upsert and `REPLACE` on `WITHOUT ROWID` tables | Refused |
| `INSTEAD OF` triggers | Refused |
| Files in UTF-16 | Refused |
| `VACUUM INTO ?` and `ATTACH ?` | Refused. This was the one failure in Folio's 215 tests |
| Several pragmas | Missing |
| Journal modes other than WAL | Always WAL |

A transaction that writes after another one changed its snapshot is refused, as in SQLite.

## If somebody tries again

These cost us the most time:

- `is_readonly` is false for a recursive query, because it fills a table of its own. To see
  whether a statement takes the write lock, look for `Insn::Transaction` with mode `Write`
  or `Concurrent`.
- A write that is cancelled inside a transaction leaves its rows visible and then refuses the
  commit. The adapter has to roll back.
- There is no hook for inserts. `last_insert_rowid` stays the same if the new row has the number
  of the last row of another table. Set it to an unused number before the statement.
- The cursor of a pragma function takes a pause for the end of a row.
- `RETURNING` makes a temporary file each time, 57 us. `PRAGMA temp_store = MEMORY` makes
  that 9 us.
- It did not build with the feature `fts` on Rust 1.100.
- On macOS the linker needs `-framework CoreFoundation`. Finch does not pass on the
  frameworks of a Rust crate yet.

**Look again when** Turso keeps or refuses text that is not UTF-8, gives the first rows of an
endless query, returns during long computation without a patch, and has the missing SQL. MVCC
becoming faster would be another reason, since several writers at once is what SQLite cannot do.

## What the work gave us

Folio's load test on Turso also ran on SQLite, to compare. It showed that our SQLite driver
could run a slow `COMMIT` twice and report an error for stored work. `48ec8901` repairs it.
