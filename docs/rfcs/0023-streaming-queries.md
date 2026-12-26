# RFC 0023: Read SQL rows one at a time

**Status:** Accepted on 23 December 2026. All steps are built.
Times still have to be measured on a quiet host. No question is open.
The [guide](../../guide/src/stdlib/sql-and-redis.md#read-rows-one-at-a-time) has the rules. *Today* describes the compiler and
library at `c3924a82` (December 2026). *Proposed* describes a possible design.
The proposed API ran against a stand-in library with a fake driver. Driver
behavior and timings come from throwaway changes to a copy of the drivers.
Bugs found on the way are in [SQL driver bugs](../sql-driver-bugs.md).

## Summary

Add one method to `sql.SqlExecutor`. It runs a statement and lends its rows
to a block:

```finch,ignore
let total = db.withRows("SELECT weight FROM birds", params: []) { rows in
    var total = 0
    for row in rows { total += (row?).int("weight")? }
    return .ok(total)
}?
```

`break` and `return` stop the statement. Each item is a `Result`, so a failure
cannot look like the last row. The connection belongs to the block and goes
back when the block ends. Memory does not grow with the number of rows, and the
database keeps its parallel plans.

`rows` is `Send`. Use every core by changing the loop, not the query:

```finch,ignore
let lines = rows.tryParMapOrdered { row in .ok(render(row)) }
for line in lines { out.write(line?)? }
```

`query` keeps its meaning: run the statement and return every row.

## Motivation

Today every way to read rows builds the complete result first:

```finch
import sql
import sqlite

func weights() -> Result<[Int], sql.SqlError> {
    let db = sqlite.inMemory()?
    _ = db.execBatch("""
        CREATE TABLE birds (name TEXT, weight INTEGER);
        INSERT INTO birds VALUES ('wren', 9), ('robin', 18), ('crow', 510);
        """)?
    // Builds every row before the closure sees the first one.
    return sql.queryAll(db, "SELECT weight FROM birds") { row in row.int("weight") }
}

func main() { print(f"{weights()!r}") }
// prints ok([9, 18, 510])
```

For three birds this is right. For a million it is not. Reading 1,000,000
rows from a 111 MB SQLite file took 785 MB with `query` and 17.5 MB with the
prototype below, in the same time. An export, a report or a search that
stops after 8 of 1,000 images should not hold the other rows.

Reading by key in groups also uses little memory. But it can see changes made
between two groups, and every order needs a matching index.

## Guide-level explanation

### Read, stop and return

*Proposed.* The block's value is the call's value. This one stops at the
first match:

```finch,ignore
func firstOver<DB: sql.SqlExecutor>(_ db: DB, _ limit: Int) -> Result<Int?, sql.SqlError> {
    db.withRows("SELECT id, weight FROM birds ORDER BY id", params: []) { rows in
        for row in rows {
            let row = row?
            if (row.int("weight")?) > limit { return .ok(.some(row.int("id")?)) }
        }
        return .ok(nil)
    }
}
```

With weights 10, 20, 30 and so on, `firstOver(db, 25)` returns `ok(some(3))`
after three rows.

### Use every core

*Proposed.* `tryParMapOrdered` decodes rows and runs the closure on many tasks.
The results come back in row order. `tryParMap` gives them as they finish.

```finch,ignore
db.withRows("SELECT id, photo FROM birds ORDER BY id", params: []) { rows in
    let thumbs = rows.tryParMapOrdered { row in
        .ok((row.int("id")?, thumbnail(row.blob("photo")?)))
    }
    for thumb in thumbs { save(thumb?)? }
    return .ok(())
}
```

If `save` is slow, the workers wait, then the reading waits, then the server
waits. A failure in a worker is an item, and leaving the loop stops the
statement. `limit:` bounds the calls in progress, for example eight downloads.
Without it there is one for each core.

Several tasks can also read the same `rows`. Each row goes to one of them. If
the statement fails, **one task gets the error and the others only end**. So
return each task's `Result` and check them all. `tryParMap` does this for you.

### An error can arrive late

A database may send 900 good rows and then fail on a division by zero. The
error is the next item. The `?` in `row?` returns it, so the lines after the
loop do not run. **Work done for earlier rows has already happened.** Write to
something that can be abandoned, or use a transaction.

### Errors of another type

Writing a file can fail with an `fs.FsError`. Pass `mapError:` to say how a
SQL error becomes your error, as `PendingFile.use` already does:

```finch,ignore
enum ExportError: Debug { case sql(sql.SqlError); case file(fs.FsError) }

func export<DB: sql.SqlExecutor>(_ db: DB, to path: String) -> Result<Int, ExportError> {
    let file = fs.openOutput(path, mode: .atomicReplace).mapError { e in ExportError.file(e) }?
    return file.use(mapError: { e in ExportError.file(e) }) { out in
        db.withRows("SELECT name FROM birds", params: [], mapError: { e in ExportError.sql(e) }) { rows in
            var count = 0
            for name in rows.tryMap({ row in row.text("name") }) {
                out.write((name?).utf8.toArray()).mapError { e in ExportError.file(e) }?
                count += 1
            }
            return .ok(count)
        }
    }
}
```

If row 5 fails, the result is `err(ExportError.sql(...))` and the old file is
still in place. `tryMap` converts each row. A column of the wrong type
becomes an error item too, and the caller may continue with the next row.

### Groups, and a second statement

Load related rows for 500 birds at a time, instead of once for each bird:

```finch,ignore
db.withRows("SELECT id, name FROM birds ORDER BY name", params: []) { rows in
    for group in iter.asStream(rows).batched(size: 500) {
        let flock = collections.collectResults(group)?
        loadNests(lookups, flock)?
    }
    return .ok(())
}
```

To load four groups at once, replace the loop with
`iter.asStream(rows).batched(size: 500).parMapOrdered(limit: 4) { group in ... }`.

`lookups` is a **second pool**. The block holds a connection of `db` until it
ends. If `loadNests` also took one from `db`, four requests on a pool of four
could each hold one and wait for another, and none would finish. A connection
of `lookups` is lent for one statement only, so it always comes back.

With one pool, end the block before the next statement. Read each group with
`query` and a key, or read a small result completely and then load the rest.

The connection itself is reading until the block ends. If the block, or a task
it started, runs `sql.exec(db, ...)` on it, every database returns
`.busy("this task is still reading rows from this connection. Read a group and
end the block first")`. A pool always refuses such a call, also if another connection
is free. Otherwise the same code would work in a test and stop under load.

The guide should add two warnings:

- **Do not wait for another lock inside the block.** Two readers that each hold
  a connection and then wait for a one-writer lock can stop each other.
- **An in-memory SQLite pool must have one connection**, because each connection
  has its own database. Use a temporary file if a block needs a second statement.

### Statements that change rows

A `withRows` call on a pool may only read. `INSERT ... RETURNING` there fails at
once, before any change: `.transaction("withRows on a pool only reads. Use
withTransaction for a statement that writes")`. Inside `withTransaction`, inside
`pinned` and on a connection you opened, writing is allowed. All its changes are
made even if the block stops early.

The reason is that an early stop on a pool may close the connection. On
PostgreSQL that would undo a write that the block had already seen.

> **Changed later:** the split of `SqlExecutor` into `SqlReader` and `SqlExecutor` made
> `withRows` a call that reads. SQLite now refuses a write in every `withRows` and `query`, also in
> a transaction. `executeReturning` runs a statement that writes and answers with rows. The
> [guide](../../guide/src/stdlib/sql-and-redis.md#code-that-only-reads) has the rules.

## Reference-level explanation

### The API

```finch,ignore
pub trait SqlExecutor {
    // dialect, execute and query are unchanged.

    /// Runs one statement and lends its rows to `body`.
    func withRows<T, E>(
        _ sqlText: String, params: [SqlValue], mapError: ((SqlError) -> E) & Send,
        _ body: (SqlRows<SqlRow, E>) -> Result<T, E>
    ) -> Result<T, E>

    /// The usual call, for a block that fails with `SqlError`.
    func withRows<T>(
        _ sqlText: String, params: [SqlValue],
        _ body: (SqlRows<SqlRow, SqlError>) -> Result<T, SqlError>
    ) -> Result<T, SqlError> {
        self.withRows(sqlText, params: params, mapError: { e in e }, body)
    }

    /// Uses one connection for `body`.
    func pinned<T, E>(mapError: ((SqlError) -> E) & Send, _ body: (Self) -> Result<T, E>) -> Result<T, E>

    func pinned<T>(_ body: (Self) -> Result<T, SqlError>) -> Result<T, SqlError> {
        self.pinned(mapError: { e in e }, body)
    }
}

/// A handle on the rows. Any number of tasks may read it.
pub class SqlRows<T, E> { /* private fields */ }   // Iterable, Item = Result<T, E>

impl<T, E> SqlRows<T, E> {
    pub func tryMap<U>(_ transform: ((T) -> Result<U, SqlError>) & Send) -> SqlRows<U, E>
}

impl<T: Send, E: Send> SqlRows<T, E> {
    pub func tryParMap<U: Send>(limit: Int = 0,
        _ transform: ((T) -> Result<U, E>) & Send) -> Stream<Result<U, E>>
    pub func tryParMapOrdered<U: Send>(limit: Int = 0,
        _ transform: ((T) -> Result<U, E>) & Send) -> Stream<Result<U, E>>
}
```

`SqlRows` is not a `Cursor`, because Finch keeps every cursor on one task. It is
an `Iterable`, like `watch.WatchBatches`. Each `for` makes a small cursor of its
own, and all of them take from the same rows. `iter.asStream(rows)` gives the
other stream methods. The names `tryParMap` and `tryParMapOrdered` are those of
`Stream`. They are members here because decoding can then use every core too.

An implementation writes the two methods with `mapError:`. The short forms only
forward to them. `withTransaction` gets the same pair. There is no default that
calls `query`: it would hide the memory cost. An implementation without them does not
compile (`E0274`). At first both had a default that returned an error, because the compiler
assumed that a trait method without a body keeps its closure, and refused the `Scope` of a
`withScope` around the block (`E0420`). It now looks at the implementations.

Neither method works through `any SqlExecutor`. Finch rejects a generic
method on an erased value (`E0277`). `withTransaction` has the same limit.

### Results, step by step

- The rows arrive in statement order, with the names, types and errors that
  `query` gives.
- After an error from the database the rows end. An error from `tryMap` does not
  end them.
- If `rows` is kept after the block, each loop over it gets one `.err(.closed)`
  and then ends. It cannot touch the connection.
- The driver settles the statement before it reports the end. A deferred
  constraint that fails at commit is an item in the loop.
- If the block returns, its result wins. An error while closing the
  statement is returned only when the block returned `.ok`.
- A block error does not undo a statement that writes. `withTransaction` does.

### Two tasks, one connection

This builds on the [shared connection and pool](0022-shared-connections.md). A connection has
turns, and each turn has a number. A block of `withRows` is **one turn of the connection**,
in which the reply is read in parts:

- Another task waits for its turn, and a cancelled wait leaves the connection alone.
- The number of the running turn is kept in a `tasks.Scoped`, which child tasks inherit. A
  call from inside the block finds it and gets `.busy` at once. This holds for the block
  itself, for a `par let` in it and for the workers of a stream.
- A turn takes the error that such calls get. So `connections` has no rule about rows:
  `Link.withTurn(refusing:)` and `Pool.withConnection(refusing:)`.
- Inside `withTransaction` the outer pool or connection still returns `.transaction`, as for
  every other statement.

One case is refused although it only had to wait: a block starts a task in a scope that was
opened *outside* it. See question 7 below.

Some waits are still not found and last until a deadline: several tasks that each
hold a connection and wait for another, and a wait for something else, such as a
lock, held by a task that needs this connection.

### What a driver writes

A driver has four parts and no rules about tasks, turns or pools:

| Part | What it does | Runs |
| --- | --- | --- |
| **Ask** | sends the statement, returns the columns or the server's error | once |
| **Next** | returns one block of rows as bytes, or the end | one task at a time |
| **Decode** | turns a block into rows and never touches the connection | on any task |
| **Stop** | discards what is left, up to a number of bytes | once, at the end |

In the library these are the `ask:` closure of `sql.readRows`, `RowReply.next`, the closure in
`RowBlock` and `RowReply.finish`. [Writing a driver](../../guide/src/stdlib/writing-a-driver.md#rows-in-parts)
has an example.

A block has whole rows, at most 64 KiB, or one larger row. It holds what has
already arrived and never waits to fill up. A plain `for` decodes one block at a
time. `tryParMap` decodes blocks on every core and then hands out **single rows**.
Handing out blocks was wrong: with a closure that waited 10 ms and `limit: 100`,
1,000 rows took 2.8 s, against 0.11 s with single rows. The workers should not
share the column names, because all of them would then update one reference count.

The shared connection and its pool must offer:

1. A hold for one block with an id, and `.busy` for a call that inherited it.
2. A turn for **next**, so that several tasks can read the same reply. Decoding
   happens outside the turn. A task that is cancelled inside **next** loses nothing: a
   driver takes a message only when all of it has arrived. A parallel stage cancels its
   workers whenever the loop stops early, and that must not close the connection. Only a
   cancelled block does.
3. A reply in parts. It is complete only when **next** or **stop** says so.
4. **Stop** on every ordinary exit, also when the block returns an error. On
   cancellation, close without waiting. If **stop** does not reach the end, close.
5. An answer to "did the pool lend this connection for this one call?". It decides
   between reading only and writing, and how far **stop** reads.
6. Rows that report `.closed` after the block.
7. Any error type, through `mapError:`.

If the statement fails before its first row, the block does not run. If the block returned
`.ok` without reading to the end, an error in the rest is returned where the connection lives
on, because it can undo a transaction. On a pool nothing was written, so it is ignored.

### One rule for stopping

- **The connection has a longer life**: inside `withTransaction` or `pinned`, or
  opened by the caller. Read to the end of the reply and discard it. Closing it
  would lose the transaction, `GET_LOCK`, temporary tables and session variables.
- **A pool lent it for this one call.** Read up to 1 MiB more. If that is not the
  end, close it, and the pool opens another when it needs one.

The rule is the same for PostgreSQL, MySQL and MariaDB. For the second case the
statement runs in a read-only transaction. The server refuses a write itself, so
Finch does not guess from the SQL text.

| | SQLite | PostgreSQL | MySQL and MariaDB |
| --- | --- | --- | --- |
| **Ask** | prepare and bind | `Execute` with no row limit | prepare and execute |
| **Next** | `sqlite3_step`, up to 256 rows | bytes from the socket | bytes from the socket |
| **Stop** | finalize | the rule above | the rule above |
| Read only | [`sqlite3_stmt_readonly`][readonly] | `BEGIN READ ONLY` | `START TRANSACTION READ ONLY` |
| Extra round trips on a pool | none | none | one before, one after |
| A slow block costs the server | a snapshot | a snapshot, a lock, its workers | a snapshot, a lock |

**PostgreSQL.** The driver sends `BEGIN READ ONLY`, the statement with no row limit,
`COMMIT` and `Sync` together. Then it reads rows as they are needed. When Finch
stops reading, TCP makes the server wait. About 1 to 4 MB is on its way at any time.
[A row limit rules out a parallel plan][pgpar], so the driver sets none. With a slow
reader both parallel workers were still there, waiting.

A `SELECT` can write, for example with `nextval` or a function. Those got SQLSTATE
25006 too, as did `INSERT`, a `WITH` that writes and `FOR UPDATE`, all before any
change. After an error the driver sends `ROLLBACK`.

A server that is *computing* does not notice a closed connection. In a test it went
on for 7.3 s. With [`client_connection_check_interval`][pgconn] at one second it
stopped after 0.6 s. The driver sets it once after login, on PostgreSQL 14 and
later, and ignores a refusal. This also ends the work of a cancelled `query`.

`statement_timeout` includes the time in the block. At one second, a block that
slept for longer got "canceling statement due to statement timeout".

**MySQL and MariaDB.** The server gives up when a write waits longer than
`net_write_timeout`, 60 seconds by default. With one second and a block that slept
for four, both servers closed the connection after about 100,000 to 200,000
buffered rows. The block gets an error item. Move slow work to a group or after
the block, or raise the variable. The driver does not change it.

**SQLite.** `SqliteConn` in the runtime gains one slot for an open statement. Three
new builtins open it and read a block, read the next block, and finalize it. Each
takes the connection's mutex for one block only. The caller's code runs with the
mutex free and no blocking thread in use. The first two are `Blocking`, the last is
`Cleanup`. Each call carries the slot's generation number, so a late finalize
cannot hit a newer statement. One connection steps on one thread at a time. The
decoding is parallel, and a file database can have several readers in a pool.

`StatementBudget` covers one block at a time and also checks cancellation. A statement that
writes is the exception after its first block. SQLite has made all its changes by then, and an
interrupt would undo the whole transaction. Time in the caller's code counts toward the task's deadline only. An open statement
keeps its snapshot: a WAL checkpoint moved nothing while a block was open.

The new unsafe code finalizes the statement and copies column values. The proofs
must show that a filled slot is finalized exactly once and before `sqlite3_close`,
and that column data is copied before the next step. These are `proof_sqlite_open_statement`
and `proof_sqlite_block_copies`, with one mutation case each. Run `./scripts/verify-unsafe.sh`.

### Check against "Design for the whole machine"

- **Parallel use.** `SqlRows`, rows and connections are `Send`. The block and the
  cursor of one `for` stay on one task. The block may change the caller's local
  variables, and a cursor holds a decoded block that no other task may see.
- **Waiting.** Other tasks wait. `.busy` is for a wait that would never end, with
  the one exception above.
- **Database parallelism** is kept, and `query` gains nothing over `withRows`.
- **Memory** is bounded by the socket buffers and the blocks being decoded.
- **The short call** has no size to choose. `limit:` is only for outside limits.

## The ORM on top

`wisp_orm` needs the same shape with typed records. No ORM belongs in the
standard library. `SqlRows`, `tryMap` and `mapError:` are the general parts.
*Proposed*, and run with a miniature `Query<M>`:

```finch,ignore
impl<M: Model> Query<M> {
    func withRows<T, E, DB: sql.SqlExecutor>(
        _ db: DB, mapError: ((sql.SqlError) -> E) & Send, _ body: (sql.SqlRows<M, E>) -> Result<T, E>
    ) -> Result<T, E> {
        db.withRows(self.sql(), params: self.params(), mapError: mapError) { rows in
            body(rows.tryMap { row in read(row) })
        }
    }
}
```

The five needs from the ORM:

1. **Groups** use `batched` and `collectResults`, with a second pool for the
   related rows. Twenty requests finished with four and one connections.
2. **Typed rows** are `tryMap`. They are the same rows, so `tryParMap` works on
   them too. A row that fails to decode is an error item, never the end.
3. **Wrappers forward** in one line and never build rows:
   `self.db.withRows(sqlText, params: params, mapError: mapError, body)`.
4. **Other error types** use `mapError:`. `pinned` and `withTransaction` get it in the
   same release, so that outside implementations change once. An old wrapper that does not
   forward the new `pinned` gets an error from `withTransaction`. It never quietly stops
   pinning.
5. **A value** from the block is the value of the call.

`bird.delete(db)` in the loop is a second statement, with the rules above.

A typed loop took 2.31 s for a million rows, against 1.18 s for plain ones,
mostly because `row.decode()` builds the column names again for each row. It
should find them once per result. That helps `query` too and is a separate
change.

The stand-in ran this `Query<Bird>` with a plain loop, in groups on four tasks, and
as an ordered parallel export of 1,000 rows.

### What the compiler must promise

Nothing new. The design uses two rules that landed in December 2026:

- [`& Send` closures](0019-sendable-closures.md) let `SqlRows` keep `mapError:` and
  `tryMap` closures and still be shared. A `tryMap` closure that writes to a `var`
  gets `E0422`.
- A plain closure parameter of a trait method stays on the calling task. So the
  block of `withRows` and `pinned` may change local variables.

## Drawbacks

- Every outside `SqlExecutor` must implement `withRows` and `pinned` with `mapError:`, and
  every `SqlDriver` its `withRows(on:)`. Without them the program does not compile.
- A connection is busy for as long as the block runs. That can exhaust a pool
  or keep a WAL file large. A mistake can still hang until a deadline.
- An early stop outside a pool or in a transaction reads the whole result. Use
  `LIMIT` there. On a pool it can cost a new connection.
- A pool refuses `withRows` for statements that write.
- `tryParMap` is slower than a loop when a row needs almost no work.
- **A slow reader keeps server resources.** On PostgreSQL these are a snapshot, a
  lock on each table and the parallel workers. In a test, five slow readers held
  seven of the eight workers that `max_parallel_workers` allows, and another query
  planned two and got none. A row limit would hold the snapshot and lock as well.
- **MySQL keeps computing after a close**, for about 17 s in a test, until it next
  uses the socket.

## Rationale and alternatives

**A block for each row, with a stop value.** The request suggested
`queryEach { row in ... return .ok(.next) }`. It is safe, but a sum needs an
outer `var`, a found row needs another, and every path must name the next step.
The last, smaller group is easy to forget. Offering both would be two spellings.

**Rows returned to the caller.** An early `?` could leave the connection
busy. The block makes the usual call clean up.

**A compile error for kept rows.** `http.withResponseBody` does this
(`E0444`), but it accepts only a block written at the call. In a test, it
refused both ways to forward a `body` parameter. That would rule out pools,
wrappers and the ORM.

**Plain values instead of `Result` items.** The library could end the loop and
return the error itself. Then code after the loop runs on incomplete data. In
the test, a sum printed "sent the monthly total: 21" after 6 of 9 rows, and only
then did the call return an error. With `Result` items, forgetting the check is
a type error. In Go the caller must remember [`rows.Err()`][go].

**A `FromSqlError` trait instead of `mapError:`.** The compiler cannot infer the
error type when a result is stored and not used with `?` (`E0367`). `mapError:`
already has a precedent.

**Refuse a cycle between several tasks.** When every holder waits for this pool, the
last request could get `.busy`. That refuses a call that could succeed. In a test,
two tasks held both connections. The first waited with a deadline of 100 ms, then
the second asked. It got `.busy` at once, although the first gave up soon after. It
can be added later, and would turn a wait without end into a quick error: of 20
requests that needed a second connection from a pool of four, 17 failed and none hung.

**PostgreSQL with a row limit.** An earlier draft sent `Execute` with a limit that
doubled from 16 to 4,096. A stop is cheap. But the server then runs without
workers: a count over a million rows took 140 ms and not 58 ms. Callers had to
choose `query` for such statements. Reading everything was slower as well. SQL
cursors (`DECLARE`) also rule out parallel plans.

**A cancel request in place of closing.** It ended a statement in 10 to 20 ms and
kept the connection. A new connection took 2.7 ms, without TLS or a password. A
cancel needs a second connection each time, which may reach another server behind a
proxy. It can arrive late and hit the next statement. It cannot run while a task is
being cancelled, because it waits. MySQL would need a different method.

**A savepoint and a cancel in a transaction.** It took 5.4 ms and the transaction
went on. But going back to the savepoint undoes what the statement wrote and
releases its locks. Reading to the end changes nothing.

**Allow writes on a pool.** `INSERT ... RETURNING` of 2,000,000 rows, stopped after 8:

| Stop | Rows kept |
| --- | --- |
| close | 0 |
| cancel | 2,000,000, after the whole reply had arrived |
| read to the end | 2,000,000 |

So a fast stop is safe only if nothing was written. Reading every reply to the end
would also be safe, but then the first 8 of a million rows cost about 600 ms.

**Rows that stay on one task.** That was the earlier draft. The compiler refuses such
a source for a parallel stage (`E0445`), so all decoding ran on one core.

**A MySQL server cursor.** A stop is cheap and a slow block is safe. But the
[server][mycur] first copies the whole result to a temporary table. The first
row took 3.8 s, read a million rows and made a table on disk. With packets it
took 0.04 s and read about 2,800. That is wrong for the exports this is for.

**Build `query` on the same path?** Share statement setup, row decoding and
error handling in each driver. For SQLite, `query` can collect batches. That
halved its memory, 391 MB instead of 785 MB, for 7–10% more time. Do it as a
separate change with its own measurements.

### Measurements

One million rows of 100 bytes on shared Apple silicon Macs with servers in a local
virtual machine, minimum and median of five runs:

| Read everything on one task | Time | Peak memory |
| --- | --- | --- |
| SQLite `query` | 1.15 / 1.17 s | 785 MB |
| SQLite, blocks of 256 rows | 1.18 / 1.19 s | 17.5 MB |
| PostgreSQL `query` | 3.84 / 4.15 s | 383 MB |
| PostgreSQL, no row limit | 3.86 / 3.88 s | 9.7 MB |
| PostgreSQL, limit of 16 doubling to 4,096 | 4.11 / 4.26 s | 9.7 MB |
| MySQL `query` | 3.51 / 3.52 s | 383 MB |
| MySQL, packets | 3.24 / 3.31 s | 9.8 MB |

The finished version read 1,000,000 SQLite rows on Linux arm64 with a peak of 38 MB in a loop
and 41 MB with `tryParMapOrdered`, against 498 MB for `query`. While it read 100,000 rows of
1,000 bytes from PostgreSQL, MySQL and MariaDB, the program grew by less than 100 KB.

With 200 rows of 1 MiB, PostgreSQL used 282 MB for `query`, 16 MB for the loop and
26 MB for eight workers. Stopping after 8 of a million rows took 42 ms on a pool and
1.9 s on a pinned connection.

**Parallel work** ran on Linux arm64 with ten cores, against a program that sends
prepared PostgreSQL replies. Other work gave the host a load of 8 to 14, so these
times are rough. Median of three:

| | Loop | `limit: 1` | `limit: 10` | `limit: 40` |
| --- | --- | --- | --- | --- |
| 50,000 rows, 0.1 ms of work each | 5.0 s | 5.5 s | 1.6 s | 1.4 s |
| The same, without allocation counters | 5.0 s | 5.5 s | 1.7 s | 0.9 s |
| 1,000,000 rows, no work | 6.2 s | | 9.4 s | |

Peak memory was 28 MB for 50,000 rows, 91 MB for a million and 106 MB for three
million, so it is bounded, but the first version should keep fewer blocks in memory.
Against the real server with eight workers, 50,000 rows with work took 2.1 s and not
4.9 s. Both of its parallel workers ran, and waited when Finch was slow. A worker
that failed on row 1,000 stopped everything after 19 to 85 ms.

For rows that need almost no work, use the plain loop: handing over single rows costs
more than it gains. Two things in the runtime, not in SQL, held back the rest:

1. **Every allocation updated counters that all cores shared.** A program that only
   builds strings took 628 ms on one task and 2,668 ms on eight. Without the counters
   it took 609 and 110 ms. `c3924a82` has since removed them from ordinary builds.
   The first row of the table still includes them.
2. **A parallel stream stage left cores idle.** With 5,000 heavy items, the stage took 4.1 s
   and `Array.parMapOrdered` 1.1 s. The task that reads the source gave up its turn after
   starting each worker, so the workers began on its thread, and a started task never leaves
   its thread. Without that pause it took 1.3 s, but a million light items took 5.7 to 13.6 s
   and not 0.8 s. So the pause could not simply go.

   Now the stage looks at the time of each call. As long as no call takes more than 100 µs,
   it does what it did. After a longer one, the pause goes away, and a worker whose thread has
   other tasks to run continues as a new task that an idle thread takes. In a test with four
   threads, 200 to 330 of 400 calls ran on all four at once. Before, none did. The times have
   to be measured again on a quiet machine.

## Prior art

- **A cursor the caller closes.** Go's [`Rows`][go], the .NET
  [`DataReader`][reader], which has exclusive use of its connection, and
  [`pg-cursor`][pgcursor], which reads portals.
- **A cursor or stream of fallible items.** [`rusqlite`][rusqlite],
  [`sqlx`][sqlx], [PostgresNIO][nio] and Python's [`sqlite3`][pysqlite].
- **Portals or server cursors in a transaction.** [`tokio-postgres`][tokpg],
  [PostgreSQL's JDBC driver][jdbc] and Ecto's [`Repo.stream`][ecto].
  [psycopg][psycopg] transfers everything unless asked for a server cursor.
- **MySQL packets.** [Go's driver][gomysql] and [Connector/J][cj] read the rest
  on close. Connector/J also changes `net_write_timeout` while streaming.
- **By key.** Rails' [`find_each`][rails] ignores the order of the query.

## Implementation plan

1. *Done.* Land the shared connection and pool.
2. *Done.* Let a parallel stream stage use every core. See [Measurements](#measurements).
3. *Done.* Give `pinned` and `withTransaction` `mapError:`.
4. *Done.* Add `SqlRows` and `withRows` to `sql`, with `MockSqlDb`. The mock can place an
   error after a given number of rows.
5. *Done.* Add the SQLite statement slot, its proofs and the driver.
6. *Done.* Add PostgreSQL and MySQL, each with replies checked byte for byte in
   `server_tests.finch`.
7. *Done.* Update `sql-and-redis.md`, `writing-a-driver.md`, `resource-lifetimes.md` and the
   Finch skill. The API pages come from the declarations.

The checks for every driver run with `python3 -I scripts/test-databases.py --filter rows`,
against the real servers. What is left is to repeat the time measurements on a quiet host.

Tests for every driver:

- No rows, one row, exactly one and two batches, and a row above 64 KiB.
- Stop after row 1, a block error, a decode error in the middle, a late server
  error, cancellation while waiting and in the block, and a deadline. After
  each, the next query on the same pool gives its own answer.
- A second statement by the block, a `par let` in it and a `tryParMap` worker: on a
  connection, in a transaction and on a pool of one. Each gives `.busy`.
- An unrelated task on the same connection waits and succeeds.
- One task, one per core and 100 per core give the same rows, order and errors.
  The time falls with more cores, and memory stays within a fixed bound.
- A failing worker stops the reading, and a waiting consumer stops the server.
- PostgreSQL launches parallel workers for a `withRows` statement.
- A write on a pool is refused and changes nothing. In a transaction it is complete
  after an early stop.
- Twenty requests that stream from one pool and load from another all finish.
- MySQL: take `GET_LOCK` on a pinned connection, stop early in a large result and
  still hold the lock. The same stop on a pool replaces the connection.
- Stop inside a transaction, write and commit. Rows kept after the block.
- `query` and `withRows` agree for every value type.
- Fixed memory: 1,000,000 rows on SQLite and 100,000 on real servers. The
  repository has no job with real servers yet. This adds one on Linux.

**Before accepting**, repeat the measurements on a quiet Linux host with one, ten and
a hundred tasks: `withRows` no slower than `query`, rows of 100 bytes and 1 MiB, a
network round trip of 20 ms, and TLS.

## Unresolved questions

None. Question 7 is answered:

7. **A task from an outer scope is refused, although it only had to wait.** Answered by Ryan
   on 23 December 2026: yes, keep refusing. Checked against the numbered transactions, it still happens, and it is the rule that
   [decisions 1 and 2](0022-shared-connections.md#decisions) chose. The error is now `.transaction`
   and says what to do. This task is started in `around`, a scope that was open before the
   transaction:

   ```finch
   import sql
   import sqlite
   import tasks

   func answer(after wait: Int) -> Result<Int, sql.SqlError> {
       let pool = sqlite.openPool(":memory:", maxConnections: 2)?
       let said = Mutex<Result<Int, sql.SqlError>>(.err(.closed))
       withScope { around in
           _ = sql.withTransaction(pool) { tx in
               around.spawn {
                   tasks.sleep(milliseconds: wait)
                   let n = sql.queryOne(pool, "SELECT 42 AS n") { row in row.int("n") }
                   _ = said.update { _ in n }
               }
               tasks.sleep(milliseconds: 50)
               return .ok(())
           }
       }
       return said.read()
   }

   func main() {
       print(f"{answer(after: 0)!r}")
       print(f"{answer(after: 200)!r}")
   }
   // prints err(SqlError.transaction("this pool is in use by the block around this call; use the one that the block receives"))
   // prints ok(42)
   ```

   Finch cannot let the first task wait instead. The block may be waiting for that task, and
   then neither would ever go on. A run where the block did wait got the same error at once and
   did not hang. Start such a task before or after the block, or give it a second pool.

Decided on 23 December 2026:

- `withRows` on a pool refuses writes. The error is clear, immediate and always the same.
- A pool may close a connection if the reader stops early and much is left.

Answered: `SqlError.busy` is its own error. The [pools](0022-shared-connections.md#what-the-pool-does)
return it when a task waited in vain for a connection.

## Future possibilities

- **Read one table over several connections.** The bytes of one connection arrive in
  order, so one core reads them. A large export could use several. On PostgreSQL one
  transaction calls `pg_export_snapshot()`, and the others start with `REPEATABLE
  READ` and [`SET TRANSACTION SNAPSHOT`][pgsnap], so all see the same data. Each then
  reads one range of `ctid` or of a key. The first transaction must stay open while
  the others start. It needs a table and not any statement, gives no order across
  the ranges and uses several connections, so it should be a call of its own. MySQL
  can start transactions with a consistent snapshot but cannot share one.
- **Stop a MySQL statement with `KILL QUERY`** from a second connection, so that the
  server does not go on computing. It must not hit the next statement, and a proxy
  may route it elsewhere.

## References

All pages linked here were opened, except those on `dev.mysql.com`, which
refused the requests. MySQL's behavior comes from its [server source][myproto],
MariaDB's [manual][maexec] and the tests. SQLite's behavior is described under
[close][close], [WAL][wal] and [`RETURNING`][returning].

[readonly]: https://www.sqlite.org/c3ref/stmt_readonly.html
[close]: https://www.sqlite.org/c3ref/close.html
[wal]: https://www.sqlite.org/wal.html
[returning]: https://www.sqlite.org/lang_returning.html
[pgpar]: https://www.postgresql.org/docs/current/when-can-parallel-query-be-used.html
[pgconn]: https://www.postgresql.org/docs/current/runtime-config-connection.html#GUC-CLIENT-CONNECTION-CHECK-INTERVAL
[pgsnap]: https://www.postgresql.org/docs/current/sql-set-transaction.html
[mycur]: https://github.com/mysql/mysql-server/blob/mysql-8.4.3/sql/sql_cursor.cc
[myproto]: https://github.com/mysql/mysql-server/blob/mysql-8.4.3/sql/protocol_classic.cc
[maexec]: https://mariadb.com/docs/server/reference/clientserver-protocol/3-binary-protocol-prepared-statements/com_stmt_execute
[go]: https://pkg.go.dev/database/sql#Rows
[gomysql]: https://github.com/go-sql-driver/mysql/blob/v1.8.1/rows.go
[rusqlite]: https://docs.rs/rusqlite/latest/rusqlite/struct.Rows.html
[sqlx]: https://docs.rs/sqlx/latest/sqlx/query/struct.Query.html
[tokpg]: https://docs.rs/tokio-postgres/latest/tokio_postgres/struct.Transaction.html
[nio]: https://github.com/vapor/postgres-nio
[pysqlite]: https://docs.python.org/3/library/sqlite3.html
[psycopg]: https://www.psycopg.org/psycopg3/docs/advanced/cursors.html
[jdbc]: https://jdbc.postgresql.org/documentation/query/
[cj]: https://github.com/mysql/mysql-connector-j/blob/9.1.0/src/main/protocol-impl/java/com/mysql/cj/protocol/a/result/ResultsetRowsStreaming.java
[pgcursor]: https://node-postgres.com/apis/cursor
[reader]: https://learn.microsoft.com/en-us/dotnet/framework/data/adonet/retrieving-data-using-a-datareader
[ecto]: https://hexdocs.pm/ecto/Ecto.Repo.html#c:stream/2
[rails]: https://api.rubyonrails.org/classes/ActiveRecord/Batches.html
