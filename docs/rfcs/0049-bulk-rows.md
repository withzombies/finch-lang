# RFC 0049: Storing many rows at once

**Status:** Accepted by Ryan on 27 December 2026, with every recommendation, and implemented. See [Store many rows](../../guide/src/stdlib/sql-and-redis.md#store-many-rows). *Today* describes the library at `a8846e37` (December 2026). Examples marked `ignore` show the proposal and do not compile.

## Summary

PostgreSQL has a fast way to take many rows, `COPY FROM STDIN`. Finch refuses it today. I propose one new method on `sql.SqlExecutor`:

```finch,ignore
db.insertRows(birds, into: "birds", columns: ["name", "weight"]) { bird in
    .ok([.text(bird.name), .int(bird.weight)])
}
```

It takes anything that `for` can read, and stores **all rows or none**. PostgreSQL uses `COPY` for it, and SQLite and MySQL use `INSERT` in a transaction. In a prototype 100,000 rows took about 0.2 s instead of 2 s, and memory stayed the same for 2,000,000.

For the other direction I propose **nothing new**. `withRows` already reads rows as they arrive, and a typed `COPY TO STDOUT` was no faster. I recommend three steps.

## Motivation

This program runs today:

```finch
import postgres
import process
import sql
import time

func main() -> Result<Void, sql.SqlError> {
    let port = Int.parse(process.envVar("PG") ?? "").unwrapOr(5432)
    let db = postgres.PostgresPool.create(postgres.PostgresConfig.connect(
        host: "127.0.0.1", port: port, user: "postgres", password: "", database: "postgres"), maxConnections: 4)
    db.execute("DROP TABLE IF EXISTS sightings")?
    db.execute("CREATE TABLE sightings (id INT8, bird TEXT, weight FLOAT8, seen DATE)")?
    print(f"{db.execute("COPY sightings FROM STDIN")!r}")

    let rows = (1...100_000).stream().map { n -> [sql.SqlValue] in
        [.int(n), .text("wren"), .float(9.5), .text("2026-12-27")]
    }.toArray()
    let plain = "INSERT INTO sightings (id, bird, weight, seen) VALUES ($1, $2, $3, $4)"
    print(f"{sql.execBatchTransactional(db, plain, batch: rows)!r}")
    let began = time.elapsed()
    print(f"{sql.execBatchTransactional(db, plain.replacing("$4", with: "$4::date"), batch: rows)!r}")
    print(f"{(time.elapsed() - began).asMilliseconds()} ms")
    db.close()
    return .ok(())
}
```

With PostgreSQL 19.0 it prints:

```text
err(SqlError.syntax("COPY FROM STDIN and COPY TO STDOUT are not supported, but the server runs the query inside the second. Use executeEach or withRows"))
err(SqlError.syntax("column \"seen\" is of type date but expression is of type text (SQLSTATE 42804)"))
ok(100000)
1734 ms
```

An import with `executeEach` has four problems:

- **It is slow.** The server runs one statement for each row. Outside a transaction it also writes to the disk for each: 500 rows took 3.6 s.
- **All rows have to be in memory**, because `batch:` is an array. A program that wants less has to build groups and its own transaction.
- **It is easy to store half.** Outside a transaction, the rows before an error stay.
- **Dates, UUIDs, decimals and JSON need a cast** in PostgreSQL, one for each column.

Anyone who loads a file, fills a test database, or moves rows between two databases meets all four.

## Guide-level explanation

### Store many rows

```finch,ignore
import sql

struct Bird { let name: String; let weight: Int; let seen: String? }

func save<DB: sql.SqlExecutor>(_ db: DB, _ birds: [Bird]) -> Result<Int, sql.SqlError> {
    db.insertRows(birds, into: "birds", columns: ["name", "weight", "seen"]) { bird in
        .ok([.text(bird.name), .int(bird.weight), bird.seen.toSqlValue()])
    }
}
```

The block makes one row from one item, with a value for each column. The call returns how many rows were stored. If anything fails, **no row is stored**: a value that the database refuses, an error of the block, a lost connection, or a cancellation.

The first argument can be an array, a range, a stream or the rows of another query. `insertRows` takes the next item only when the database has room. So a stream of 2,000,000 items needs no more memory than one of 100,000.

`columns` is required, and its order is the order of the values. The library quotes all names, so write them exactly as the database has them. For a table in another schema, add `schema: "archive"`.

### Which call to use

| You want to | Call |
| --- | --- |
| Add many new rows to one table, all or none | `insertRows` |
| Run any other statement many times: `UPDATE`, `DELETE`, `INSERT ... ON CONFLICT` | `executeEach` |
| Keep the rows before an error | `executeEach` outside a transaction |
| Get back the new ids | `executeReturning` |
| Copy inside **one** database | `execute("INSERT INTO ... SELECT ...")`, so that no row travels |
| Read many rows | `withRows` |

`COPY` has no `ON CONFLICT`. To update rows that exist, use `insertRows` into a temporary table and then one `INSERT ... SELECT ... ON CONFLICT`, both in one `withTransaction`.

### Move rows between databases

`withRows` lends rows that may be an error. The `?` in the block passes that error on, and then nothing is stored:

```finch,ignore
func move<A: sql.SqlReader, B: sql.SqlExecutor>(from old: A, to new: B) -> Result<Int, sql.SqlError> {
    old.withRows("SELECT name, weight FROM birds", params: []) { rows in
        new.insertRows(rows, into: "birds", columns: ["name", "weight"]) { row in .ok((row?).values) }
    }
}
```

This is import and export in one, from any database to any other. If the new one is slow, the old one waits.

### Use every core

The block runs on the calling task, one item after the other. If making a row is real work, do it before:

```finch,ignore
let rows = photos.stream().parMapOrdered { photo in describe(photo) }
db.insertRows(rows, into: "photos", columns: ["id", "words"]) { found in
    let photo = found?
    return .ok([.int(photo.id), .text(photo.words)])
}
```

### Write rows to a file

That is `withRows`, as [the guide](../../guide/src/stdlib/sql-and-redis.md#read-rows-one-at-a-time) shows today.

### Mistakes

A row with the wrong number of values stops the import. Proposed text:

```text
syntax error: row 7 has 2 values for 3 columns
```

A value that does not fit names its row and column. This is the text of the prototype:

```text
server error: invalid input syntax for type double precision: "heavy" [COPY birds, line 50000, column weight: "heavy"] (SQLSTATE 22P02)
```

Asking the same pool from inside the block would need a second connection while the first is held. It returns an error at once, as in `withRows`:

```text
connection is busy: this task is still storing rows over a connection of this pool. Read what the rows need first, or use a second pool
```

## Reference-level explanation

### Signatures

```finch,ignore
// in trait sql.SqlExecutor, with a default
func insertRows<S: Iterable & Send, E>(
    _ items: S, into table: String, schema: String = "", columns: [String],
    mapError: ((SqlError) -> E) & Send, _ row: (S.Item) -> Result<[SqlValue], E>
) -> Result<Int, E>
// An empty `schema` means none. And the same without mapError:, where the block fails with SqlError.
```

There is **no new trait**. Every function that takes a `SqlExecutor` can use the method: with a connection, a pool, a transaction, `withRollback` or a mock. `mapError:` works as in `withRows` and `withTransaction`.

`S` must be `Send`, because reading a stream such as `parMapOrdered` starts tasks. Without the bound the compiler refuses the PostgreSQL version (`E0421`). Arrays, streams, ranges and `SqlRows` fulfil it if their items do.

### What each database does

| | How | Where a failure leaves an outer transaction |
| --- | --- | --- |
| PostgreSQL | `COPY "birds" ("name", "weight") FROM STDIN` | It has failed, as after every failed statement. A `withTransaction` around the import makes a savepoint |
| SQLite, MySQL, mocks | The default: `withTransaction`, and in it `executeEach` for groups | It goes on. Only the import is undone |

A group of the default ends at 256 rows or about 1 MiB. MySQL still needs one round trip for each row, so there the gain is one call and no half import, and not speed. MySQL tables without transactions, such as MyISAM, keep half an import. The guide already says this about transactions.

The driver chooses `COPY` because it is the PostgreSQL driver. It never reads SQL text or the data to decide.

### Text, not binary

`COPY` can send values as text or in PostgreSQL's binary form. I recommend **text**.

- **Text is safe.** Binary has no types on the wire. I sent the 8 bytes of the integer 5 to other columns:

  | Column | Binary | Text |
  | --- | --- | --- |
  | `timestamptz` | **Stored `2000-01-01 00:00:00.000005`** | Refused, with row and column |
  | `float8` | **Stored `2.5e-323`** | Stores 5 |
  | `int4` | Refused | Stores 5 |

- **Text takes every type.** The server reads a date, `numeric`, `uuid`, `jsonb`, an array or an enum as it reads a literal. No cast is needed. Binary needs an encoder for each type and a question about the columns first.
- **Text costs little.** With `psql` the same 100,000 rows took 287 ms as text and 234 ms as binary. Only bytes suffer: they double, because text means hexadecimal.

Values are those of the rest of `sql`. `pgEncodeParam` already makes the text of numbers, booleans and strings. New are only the escapes for backslash, tab and line ends, `\N` for `NULL`, and hexadecimal for `.blob`. An empty string and `NULL` stay different.

One rule differs from `INSERT`: the server reads the text as the type of the column and converts nothing. `.float(3.0)` into an `int4` column is refused.

### Order of events

1. The driver borrows a connection and sends the statement. If the table or a column does not exist, the call fails here, and no item was taken.
2. It takes items, and sends when 64 KiB are ready. `writeAll` waits while the server is busy, and so do the items.
3. **A child task reads the answers all the time.** A trigger can send a `NOTICE` for each row. If nobody read them, both sides would wait for each other forever.
4. When the child sees an error, the loop stops at the next item. In the prototype that was about 650 rows after the bad one.
5. After the last item it sends `CopyDone`. Only this message makes the server store anything. The number of rows comes from the server, because a trigger can leave rows out.

No items at all is a normal import of 0 rows. It still asks the server, so a wrong name does not stay hidden.

### Failure

| What happens | What the driver does | Result |
| --- | --- | --- |
| The block returns an error, or a row has the wrong length | Sends `CopyFail` and reads to the end | That error. The connection goes on |
| The server refuses a row | Stops sending and reads to the end | The server's error with the row. The connection goes on |
| The task is cancelled | Closes the connection, because cleanup may not wait | Nothing is stored. The pool opens a new one for the next caller |
| The connection breaks before `CopyDone` | Closes it | `.connection`. Nothing is stored |
| It breaks after `CopyDone`, outside a transaction | Closes it | `.mayBeStored`, [as for every write](../../guide/src/stdlib/sql-and-redis.md#is-the-write-stored) |

There is no object to finish or close, so nobody can forget it. Leaving the call early is always a failure and never "done".

PostgreSQL writes rows to the table while they arrive. After a failure nobody sees them, but they take space until the next `VACUUM`.

### Whole machine

- **Parallel use:** any number of tasks can import through one pool, each over its own connection. One import is one task and one server process. Several at once are faster, but each is stored alone.
- **Tasks move:** nothing is tied to a thread.
- **One worker or many:** order, failure and count are the same.
- **Bounded memory:** 64 KiB and one row for PostgreSQL, one group for the others. There is no size to set.
- **A slow source** holds a connection and an open transaction. On SQLite it also holds up every other writer. Fetch first what is slow.

### Limits of PostgreSQL

- **Row-level security:** the server refuses `COPY FROM` for a role that the policies apply to, and says `Use INSERT statements instead`. The driver passes this on and does **not** change to `INSERT` by itself. The guide names `execBatchTransactional`.
- **An identity column** that is `GENERATED ALWAYS` takes the given number, which `INSERT` refuses. Leave such a column out of `columns`, and the server counts.
- **Rules** do not run. Triggers, defaults and constraints do.
- **A view** needs an `INSTEAD OF INSERT` trigger.
- **Names above 63 bytes** are refused before anything is sent. The server would cut them and could meet another table.

`COPY` as text in `execute` stays refused. Its error then names `insertRows` in place of `executeEach`.

### Reading: why nothing new

| 100,000 rows of 4 columns, no work in the loop | Time |
| --- | --- |
| `withRows`, typed rows | 84 ms |
| `COPY TO STDOUT`, typed rows | 81 ms |
| `COPY TO STDOUT`, only bytes | 19 ms |
| `SELECT`, only bytes | 26 ms |

Making values takes the time, and it is the same work for both. `COPY TO` would also be worse to use:

- It **cannot have parameters**: `bind message supplies 1 parameters, but prepared statement "" requires 0`. Values would have to be pasted into the SQL.
- It does not say the types of the columns.

What only `COPY TO` can do is let the *server* write CSV. See [Future possibilities](#future-possibilities).

## Drawbacks

- **One name, two ways.** PostgreSQL does not treat `COPY` and `INSERT` the same, as the list above shows. Row-level security is the one that people will meet.
- `SqlExecutor` gets another method, and wrappers such as `SqlPool` and `UndoneTransaction` have to pass it on.
- A source that only its own task can use, such as a class with a mutable field, does not fit `S: Send`.
- An item needs a block even if it is a finished row: `{ row in .ok(row) }`.
- `executeEach` in a transaction still exists and looks similar. The table above has to be in the guide.

## Rationale and alternatives

| Alternative | Why not |
| --- | --- |
| **Do nothing** | Ten times slower on PostgreSQL. Every program builds its own groups and transaction. |
| **`postgres.copyRows` for PostgreSQL only** | Honest about `COPY`. But a function for any `SqlExecutor` could not use it, so moving rows and filling test data would need one version for each database. |
| **A trait of its own, `BulkLoader`** | All databases can do this, and a second trait would only repeat `SqlExecutor` in every signature. |
| **Make `executeEach` use `COPY`** | The driver would have to read the SQL and guess. |
| **A writer:** `withImport { out in out.write(row)? }` | Needs a second thing to learn, and tasks could write after an error. Taking items is how the rest of Finch reads. |
| **Rows without a block:** `insertRows(birds.stream().map { ... })` | Tried first. The compiler cannot know what `.text(...)` means inside that `map`, so each caller must write `{ bird -> [sql.SqlValue] in`. Rows that can fail would need a second method. |
| **`Encode` for a struct** | Short, but a renamed field would silently mean another column. It can come later on top. |
| **`INSERT ... SELECT unnest($1, $2)`** | Works with row-level security. But it needs an array and a type for each column, and builds each group in memory. |
| **`COPY FROM ... ON_ERROR ignore`** | Leaves out bad rows, which is the opposite of all or none. |

## Prior art

| System | What it does | What it teaches |
| --- | --- | --- |
| **libpq** | [`PQputCopyEnd`](https://www.postgresql.org/docs/current/libpq-copy.html) with a text makes the import fail. The result comes later from `PQgetResult`. It [reads notices](https://github.com/postgres/postgres/blob/0e333aa01722b1e77bf269987410cbe20076dd74/src/interfaces/libpq/fe-exec.c#L2724) while it sends | Read while you send. The two steps at the end are easy to get wrong. |
| **pgx**, Go | [`CopyFrom`](https://github.com/jackc/pgx/blob/f983d5bc589a32568a647b1360d92a338dfceb82/copy_from.go) takes table, columns and a source that it pulls from. Quotes the names. Binary only, so it asks for the types first, and [enums must be registered](https://pkg.go.dev/github.com/jackc/pgx/v5#Conn.CopyFrom) | The closest to this proposal. We leave out the binary part and what follows from it. |
| **Npgsql**, .NET | Until 4.0, disposing the importer *stored* the rows, also after an exception. The author called it ["a pretty serious design flaw"](https://github.com/npgsql/npgsql/issues/1646), and [every program had to add `Complete()`](https://www.npgsql.org/doc/release-notes/4.0.html). A wrong type in binary can mean [silent corruption](https://www.npgsql.org/doc/copy.html) | Success must be explicit. Here it is the normal end of the source. And: text. |
| **rust-postgres** | [`finish` must be called](https://docs.rs/tokio-postgres/latest/tokio_postgres/struct.CopyInSink.html), or the import is undone. The caller writes the SQL and the bytes. [`copy_out` once took parameters](https://github.com/rust-postgres/rust-postgres/issues/523), which never worked, and lost them | The safe default is right. `COPY TO` with parameters is impossible. |
| **sqlx**, Rust | The caller sends bytes, and must call [`finish` or `abort`](https://docs.rs/sqlx/latest/sqlx/postgres/struct.PgCopyIn.html). Otherwise the next use of the connection returns an error | A mistake here must not hit the next borrower. |
| **psycopg 3**, Python | [`write_row` in a `with` block](https://www.psycopg.org/psycopg3/docs/basic/copy.html). An exception undoes all. Binary has "no cast rules". Rows that are read are plain strings, unless the program names the types | A block is safe. Typed reading from `COPY` needs help from the caller. |
| **JDBC** | [`copyIn(sql, InputStream)`](https://jdbc.postgresql.org/documentation/publicapi/org/postgresql/copy/CopyManager.html). The caller writes CSV | Good for files, and leaves quoting and `NULL` to everyone. |
| **MySQL** | [`LOAD DATA LOCAL`](https://dev.mysql.com/doc/refman/9.1/en/load-data-local-security.html) lets the *server* ask the client for a file, any file. Off by default | Not a base for a common method. `INSERT` is. |

The same task in Go and Python, from the documentation and not run:

```go
n, err := conn.CopyFrom(ctx, pgx.Identifier{"birds"}, []string{"name", "weight"},
    pgx.CopyFromSlice(len(birds), func(i int) ([]any, error) {
        return []any{birds[i].Name, birds[i].Weight}, nil
    }))
```

```python
with cursor.copy("COPY birds (name, weight) FROM STDIN") as copy:
    for bird in birds:
        copy.write_row((bird.name, bird.weight))
```

## Verification

- **One suite for all databases:** the same rows, failures and counts on SQLite, PostgreSQL 15 and 19, MySQL and a mock.
- **Values:** random text with tabs, line ends, backslashes and `\.`, bytes, `NULL` and empty strings go through `insertRows` and back through `withRows` unchanged.
- **A scripted server** cuts the connection before and inside each message. After each cut nothing is stored, or the result is `.mayBeStored`. One silent half import stops the design.
- **Cancellation** at any point: no row, no open `COPY` on the server, and the next caller gets a clean connection.
- **Notices:** a trigger that sends more than fits between the two must not stop the import.
- **Memory:** a fixed limit for the process at 100,000 and 2,000,000 rows, also with large `.blob`s.

## Plan

| Step | Work | Go on when |
| --- | --- | --- |
| 1 | *Done.* `insertRows` with its default, `schema:`, `SqlPool` and `UndoneTransaction`. The guide chapter with the table above | The suite passes on all databases with `INSERT` |
| 2 | *Done.* `COPY` in `postgres`, and the place of a failed row in its errors | The same suite and the scripted server pass |
| 3 | *Done.* Better texts for a refused `COPY`. An import and an export of a file as an example in the guide | |

Step 1 is useful alone. On PostgreSQL its `INSERT` would still need casts for dates and the like, so the two should be released together. No change to the compiler or the runtime is needed.

### What was built differently

- **A call from inside the block** returns `.busy` on PostgreSQL and on every `SqlPool`. On one SQLite or MySQL
  connection, a `SqlitePool` and a mock it returns `.transaction`, because the default is a transaction and they already
  refuse it that way.
- **No items at all** only asks the server on PostgreSQL. The default sends nothing between `BEGIN` and `COMMIT`, so a wrong
  name stays hidden there.
- **A lost connection** is `.mayBeStored` only if the end of the rows was sent. The prototype also sent the end after it had
  seen an error, so it said `.mayBeStored` more often than needed.
- **`sql.InsertTarget`**, `sql.stillStoring` and `sql.stillStoringPool` are public, for authors of other drivers.
- **A cursor over an open file is not `Send`.** So the guide imports a file in parts, with one `insertRows` for each and one
  `withTransaction` around them.

### Times of the finished version

100,000 rows of 4 columns, two runs each on 27 December 2026. Another build was running on the machine, so the numbers are rough.

| Database | `execBatchTransactional` | `insertRows` |
| --- | --- | --- |
| PostgreSQL 19.0 | 982 and 1,004 ms | 160 and 174 ms |
| MySQL 8.4 | 8,483 and 13,020 ms | 8,047 and 10,513 ms |
| SQLite, in a file | 128 and 108 ms | 98 and 121 ms |

The table had no date, unlike that of the prototype.

## Unresolved questions

- **200. Should `insertRows` be a method of `SqlExecutor` for all databases, where PostgreSQL uses `COPY`?** **Answered** on 27 December 2026: yes. It is the main decision here. The other choice is `postgres` only.
- **201. Should the call take any items and a block that makes the row, as its only form?** **Answered** on 27 December 2026: yes.
- **202. Should values travel as text and not in binary?** **Answered** on 27 December 2026: yes.
- **203. Should reading stay with `withRows`, without a `COPY TO STDOUT`?** **Answered** on 27 December 2026: yes. This holds until somebody needs CSV from the server.
- **204. Should an import into a table with row-level security return the server's error, and not change to `INSERT` silently?** **Answered** on 27 December 2026: yes.

## Future possibilities

- **CSV from and to the server**, as bytes: `postgres.withCsv(db, "SELECT ...") { chunks in ... }`, and the same for a CSV file that is loaded as it is. Fast, because Finch makes no values. The query could have no parameters.
- `insertRows` for a struct with `Encode`, with the columns still named.
- `INSERT` with several rows in one statement, to save MySQL its round trips.
- Making the text of a row on a second core. The server is the slower side today, so this waits.

## What was checked

**Run** on one Linux arm64 machine (10 cores, nearly idle) with PostgreSQL 19.0 in a container, disk writes on, optimized build at `a8846e37`. The table had 4 columns and a primary key.

| 100,000 rows | Time |
| --- | --- |
| `executeEach` alone | 3.6 s for **500** rows, one run |
| `execBatchTransactional` | 2,064 and 2,181 ms |
| `COPY` from the prototype | 185 and 225 ms, of which 21 ms made the rows |
| `psql \copy` of a finished file | 287 ms as text, 234 ms as binary, one run |

These are rough numbers from one or two runs. The prototype still took finished rows then. The block came later and was not timed. Peak memory with one import and one `withRows` was 35 MB for 100,000 rows and 36 MB for 2,000,000.

**The prototype** has about 200 lines in a copy of the `postgres` module, over a pool of `connections`:

| Check | Result |
| --- | --- |
| Tabs, line ends in JSON, bytes, `NULL`, date, `numeric`, `uuid`, `jsonb` | Stored without a cast. Text, bytes, `NULL`, `numeric` and JSON were compared after reading back |
| Row 50,000 of 2,000,000 is bad | Error with row and column after about 50,650 items. 0 rows, same connection |
| The source fails at item 60,000 | Its own error. 0 rows, same connection |
| Cancelled after 450 ms | 0 rows, no `COPY` left on the server. The next import got a new connection and worked |
| 50 MB of notices from a trigger | All 50,000 rows |
| A failed import in a transaction | The next statement got `25P02`, and the transaction was undone |
| A query on the connection from inside the source | `.busy` |
| `pg_terminate_backend` in the middle | `.mayBeStored`, although nothing was stored. The last bytes were already on their way, so the client could not know |

The default ran as a trait method on SQLite: all or none, and rows moved from SQLite to PostgreSQL and back. A `SELECT` that divided by zero in row 200,000 of 300,000 left the target as it was. The table under *Text, not binary*, row-level security, identity columns, views and parameters were tried with `psql`. In that table, the two "Stores 5" are what the documentation says and were not run. The signature with `schema:` and `mapError:` and the examples under *Guide-level explanation* compile against a stand-in trait.

**The prototype does not have** `schema:`, the check of long names, the limit of 1 MiB for a group, or the method on `SqlPool` and `UndoneTransaction`.

**Only read:** that rules do not run, the space that a failed import takes, and all other clients.

**Guessed:** that 64 KiB, 256 rows and 1 MiB are good sizes.

**Not tried:** MySQL, mocks, PostgreSQL 15, macOS, x64, one worker, TLS, poolers such as PgBouncer, several imports at once, large `.blob`s.

## References

- PostgreSQL: [`COPY`](https://www.postgresql.org/docs/current/sql-copy.html), [messages of `COPY`](https://www.postgresql.org/docs/current/protocol-flow.html#PROTOCOL-COPY)
- [RFC 0023 on reading rows](0023-streaming-queries.md), whose `withRows` is the other direction
- [RFC 0037 on SQL transactions and errors](0037-sql-transactions-and-errors.md), for `.mayBeStored`
- [SQL and Redis in the guide](../../guide/src/stdlib/sql-and-redis.md)
