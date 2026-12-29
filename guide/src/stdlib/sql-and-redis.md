# Composable SQL & Redis (`sql`, `sqlite`, `postgres`, `mysql`, `redis`)

[API reference](../api/index.md) · [`sql`](../api/sql.md) · [`sqlite`](../api/sqlite.md) · [`postgres`](../api/postgres.md) · [`mysql`](../api/mysql.md) · [`redis`](../api/redis.md)

Try a Redis counter without starting a server. The in-memory store treats a
missing counter as zero and returns the new total after each update.

```finch
import redis

func main() -> Result<Void, redis.RedisError> {
    let store = redis.InMemoryKvStore.create()
    let first = store.incrBy("visits", by: 2)?
    let next = store.incrBy("visits", by: 1)?
    precondition(first == 2 && next == 3)
    return .ok(())
}
```

Finch provides two **database-agnostic traits** (`sql`), `SqlReader` for code that only reads and `SqlExecutor` for code that also writes. They are implemented identically by **`sqlite`** (native `libsqlite3`), **`postgres`** (pure-Finch PostgreSQL v3.0 wire protocol with SCRAM-SHA-256 & STARTTLS), **`mysql`** (pure-Finch MySQL v10 prepared binary protocol with `caching_sha2_password` & `CLIENT_SSL` STARTTLS), and **`MockSqlDb`**—alongside a pure-Finch RESP2/RESP3 **`redis`** client and `KvStore` trait. PostgreSQL, MySQL and Redis can connect directly, through a SOCKS5 or HTTP `CONNECT` proxy, or in memory for tests. All of them share connections between tasks by the same rules, which come from one module. To add a client for another server, read [Writing a driver](writing-a-driver.md).

---

## Database-Agnostic SQL (`import sql`)

| API | Description |
| :--- | :--- |
| `SqlReader` | `query` and `withRows`. Every connection and pool implements it, also those that can only read. See [Code that only reads](#code-that-only-reads). |
| `SqlExecutor` | A `SqlReader` that also has `execute`, `executeReturning` and transactions. Implemented by `SqliteDb`, `SqlitePool`, `PostgresConn`, `PostgresPool`, `MySqlConn`, `MySqlPool`, and `MockSqlDb`. |
| `SqlPool<D>`, `SqlDriver` | The pool behind `PostgresPool` and `MySqlPool`, and what a driver tells it. See [Writing a driver](writing-a-driver.md#drivers-for-sql). |
| `SqlValue`, `ToSqlValue`, `SqlRow`, `QueryResult`, `ExecOutcome`, `SqlError`, `Violation` | Typed SQL values, named/indexed row getters (`row.int("id")`, `row.text("name")`), and normalized errors (`.constraint`, `.syntax`, `.transaction`, `.server`, `.connection`). |
| `SqlDialect` & `rewritePlaceholders` | Quote- and comment-aware placeholder rewriting between `$1, $2` and `?` across PostgreSQL, MySQL, and SQLite. |
| `db.execute(text)`, `db.execute(text, params: values)` | Runs one statement that returns no rows, on any `sql.SqlExecutor`. |
| `db.insertRows(items, into: table, columns: names) { item in ... }` | Adds many rows to one table, all or none. See [Store many rows](#store-many-rows). |
| `sql.execBatch`, `sql.execBatchTransactional` | Batched statement execution on any `DB: sql.SqlExecutor`. `execBatch` and `execBatchTransactional` return `Result<Int, SqlError>` (total `rowsAffected`; `.ok(0)` without contacting `db` for an empty batch). |
| `sql.queryAll`, `sql.queryOne`, `sql.queryOptional` | Generic helpers that read and decode rows from any `DB: sql.SqlReader`. |
| `sql.withTransaction`, `sql.withRollback` | Run a block on one connection of any `DB: sql.SqlExecutor`. |
| `withRows`, `sql.SqlRows` | Reads the rows while the database sends them. See [Read rows one at a time](#read-rows-one-at-a-time). |
| `sql.decodeRow`, `SqlRow.decode()`, `sql.queryOneDecoded`, `sql.queryAllDecoded` | Synthesized `Decode` row mapping: matches exact column names first, then `camelCase` → `snake_case` (plus case-insensitive fallback), and accepts both SQL `Bool` and the integers `0` and `1` for `Bool` fields (any other number is an error, as in `row.bool`), mapping `NULL` to `nil` for optionals and honoring declared field defaults. |
| `connections.WireDialer`, `WireTlsPolicy` | How a driver reaches its server: `tcp`, `memory`, `socks5`, `httpConnect`, `withTls`. |

```finch
import sql

struct User: Equatable {
    let id: Int
    let name: String
}

func decodeUser(_ row: sql.SqlRow) -> Result<User, sql.SqlError> {
    let id = row.int("id")?
    let name = row.text("name")?
    return .ok(User(id: id, name: name))
}

func findUser<DB: sql.SqlReader>(_ db: DB, id: Int) -> Result<User?, sql.SqlError> {
    return sql.queryOptional(
        db,
        "SELECT id, name FROM users WHERE id = $1",
        params: [.int(id)],
        decodeRow: decodeUser
    )
}
```

### Code that only reads

Ask for a `sql.SqlReader` if your function only reads. It then takes every connection, pool and
transaction, and also a pool that cannot write:

```finch
import path
import sql
import sqlite
import tempfile

func names<DB: sql.SqlReader>(_ db: DB) -> Result<[String], sql.SqlError> {
    sql.queryAll(db, "SELECT name FROM birds ORDER BY name") { row in row.text("name") }
}

func show(_ file: String) -> Result<Void, sql.SqlError> {
    let db = sqlite.open(file)?
    _ = db.execBatch("CREATE TABLE birds (name TEXT)")?
    let added = (db.executeReturning("INSERT INTO birds VALUES (?) RETURNING name", params: [.text("wren")])?)
        .one { row in row.text("name") }
    precondition(added == .ok("wren") && names(db) == .ok(["wren"]))

    let readers = sqlite.SqlitePool.openReadOnly(path: file, maxConnections: 4)?
    precondition(names(readers) == .ok(["wren"]))
    // SQLite looks at the statement before it runs.
    precondition(readers.query("DELETE FROM birds", params: []) == .err(sql.onlyReads()))
    readers.close()
    return .ok(())
}

func main() {
    let shown = tempfile.withTempDir { folder in .ok(show(path.join(folder.path(), "birds.db"))) }
    precondition(shown == .ok(.ok(())))
}
```

A pool for reading is a `sql.SqlReader` and no `sql.SqlExecutor`.
`postgres.PostgresReadPool.create` and `mysql.MySqlReadPool.create` open one for a server, for
example for a replica. **Reject** a call that would write to it:

```finch,compile_fail
import postgres
import sql

func forget(_ pool: postgres.PostgresReadPool) -> Result<Void, sql.SqlError> {
    // error[E0368]: the pool does not implement `SqlExecutor`
    pool.execute("DELETE FROM birds").map { _ in () }
}
```

Use `execute` for a statement that writes, and `executeReturning` if it also answers with rows,
such as `INSERT ... RETURNING`. Both exist only on a `SqlExecutor`. The text of a statement is not
checked by the compiler, so this is what happens if you send a write through a call that reads:

| | `query` | `withRows` |
| --- | --- | --- |
| **SQLite**, everywhere | refused | refused |
| **PostgreSQL and MySQL**, a read pool | refused | refused |
| **PostgreSQL and MySQL**, an ordinary pool | **the write happens** | refused |
| **PostgreSQL and MySQL**, a connection or a transaction | **the write happens** | **the write happens** |

A refused statement changes nothing and returns `.err(sql.onlyReads())`. SQLite knows this from the
prepared statement. A server would need another round trip for each `query`, so the driver leaves
that to you. The connections of a read pool ask the server for it once, when they open. A
statement such as `SET` can take that back. To run SQL that you do not trust, use an account
that has no right to write.

SQLite counts some statements as writes that you may not expect: `PRAGMA journal_mode`, even without
a value, `PRAGMA wal_checkpoint`, `PRAGMA user_version = 5` and `CREATE TEMP TABLE`. Send those
with `executeReturning`. A function of your own that you call in a
`SELECT` on a server can also write. PostgreSQL refuses that where the table says *refused*.

A read pool has no transactions. If several queries must see the same state, use
`sql.withTransaction` on an ordinary pool.

### Batched Execution & Synthesized `Decode`

Instead of writing manual `decodeRow` closures for every query, derive `Decode` on your struct and use `sql.decodeRow`, `row.decode()`, `sql.queryOneDecoded`, or `sql.queryAllDecoded`. Pair them with `sql.execBatch` (or `sql.execBatchTransactional`, which wraps the batch in `sql.withTransaction` and rolls back on failure):

```finch,ignore
pub func execBatch<DB: SqlExecutor>(_ db: DB, _ query: String, batch paramsList: [[SqlValue]]) -> Result<Int, SqlError>
pub func execBatchTransactional<DB: SqlExecutor>(_ db: DB, _ query: String, batch paramsList: [[SqlValue]]) -> Result<Int, SqlError>
pub func decodeRow<T: Decode>(_ row: SqlRow) -> Result<T, SqlError>
pub func queryOneDecoded<T: Decode, DB: SqlReader>(_ db: DB, _ query: String, params: [SqlValue] = []) -> Result<T, SqlError>
pub func queryAllDecoded<T: Decode, DB: SqlReader>(_ db: DB, _ query: String, params: [SqlValue] = []) -> Result<[T], SqlError>
```

```finch
import sql

struct CrawlRecord: Equatable, Debug, Decode {
    let id: Int
    let localPath: String
    let isCached: Bool
    let note: String?
    let retries: Int = 2
}

func main() {
    // 1. Batched insert inside a transaction (returns total rowsAffected).
    let db = sql.MockSqlDb.create()
    db.inTurn("INSERT INTO crawl", [
        .exec(rowsAffected: 1, lastInsertId: .some(1)),
        .exec(rowsAffected: 1, lastInsertId: .some(2))
    ])
    let inserted = sql.execBatchTransactional(
        db,
        "INSERT INTO crawl (local_path, is_cached) VALUES ($1, $2)",
        batch: [
            [.text("/index.html"), .int(1)],
            [.text("/app.css"), .int(0)],
        ]
    )
    assert(inserted == .ok(2))
    assert(db.executedSql()[0] == "BEGIN")
    assert(db.executedSql()[3] == "COMMIT")

    // 2. Direct row decode via decodeRow / row.decode() (snake_case + 0/1 booleans).
    let row = sql.SqlRow(
        columns: ["id", "local_path", "is_cached", "note"],
        values: [.int(7), .text("/index.html"), .int(1), .nullValue]
    )
    let fromFn: Result<CrawlRecord, sql.SqlError> = sql.decodeRow(row)
    let fromMethod: Result<CrawlRecord, sql.SqlError> = row.decode()
    assert(fromFn == fromMethod)

    // 3. queryOneDecoded & queryAllDecoded.
    db.inTurn("SELECT * FROM crawl WHERE id = $1", [.rows(columns: ["id", "local_path", "is_cached", "note", "retries"], [[.int(7), .text("/index.html"), .int(1), .text("ok"), .int(5)]])])
    let one: Result<CrawlRecord, sql.SqlError> = sql.queryOneDecoded(
        db,
        "SELECT * FROM crawl WHERE id = $1",
        params: [.int(7)]
    )
    assert(one == .ok(CrawlRecord(id: 7, localPath: "/index.html", isCached: true, note: .some("ok"), retries: 5)))

    db.inTurn("SELECT * FROM crawl", [.rows(columns: ["id", "local_path", "is_cached", "note"], [
        [.int(1), .text("/a"), .int(0), .nullValue],
        [.int(2), .text("/b"), .int(1), .text("hit")],
    ])])
    let all: Result<[CrawlRecord], sql.SqlError> = sql.queryAllDecoded(db, "SELECT * FROM crawl")
    match all {
        case let .ok(items) => {
            assert(items.count == 2)
            assert(!items[0].isCached && items[0].retries == 2)
            assert(items[1].isCached && items[1].note == .some("hit"))
        }
        case .err(_) => assert(false)
    }
}
```

`execBatch` stops at the first error. Without a transaction the lists before it stay stored.
With `execBatchTransactional` nothing stays, and it is faster too:

| Driver | `execBatch` | In a transaction |
| --- | --- | --- |
| SQLite | prepares once, one call for each list | one call for up to 256 lists |
| PostgreSQL | prepares once for 256 lists, one round trip for each | one round trip for up to 256 lists |
| MySQL | prepares once, one round trip for each list | the same |

Each connection remembers its last 32 statements of up to 16 KiB. SQLite also keeps them
prepared, and MySQL does so from the second use of a text on, so the next call costs one step
less. Write a statement once with placeholders, and do not put values into its text.

MySQL keeps one form of a statement for each combination of value types, where `.nullValue`
counts as a type. With one form for all it would convert the values, and a large number in a
`.text` could lose digits. A connection keeps up to 32 forms, and those that have rested
longest make room. MySQL also prepares again after `USE`, `SET`, `CALL` and other statements
that can change the session.

All connections of a MySQL server share its `max_prepared_stmt_count`, which is 16,382 by
default. When the server has too many, a connection closes the ones that it keeps, and idle
connections of the same pool do so too. If other programs hold them all, a statement with
parameters fails with error 1461. Set another number for each connection with
`keepingStatements`. Zero keeps none:

```finch
import mysql
let config = mysql.MySqlConfig.connect(
    host: "localhost", port: 3306, user: "writer", password: "", database: "birds"
).keepingStatements(atMost: 100)
let pool = mysql.MySqlPool.create(config, maxConnections: 8)
pool.close()
```

### Store many rows

`insertRows` adds one row to a table for each item, and stores **all rows or none**:

```finch
import sql
import sqlite

struct Bird {
    let name: String
    let weight: Int
    let seen: String?
}

func save<DB: sql.SqlExecutor>(_ db: DB, _ birds: [Bird]) -> Result<Int, sql.SqlError> {
    db.insertRows(birds, into: "birds", columns: ["name", "weight", "seen"]) { bird in
        .ok([.text(bird.name), .int(bird.weight), bird.seen.toSqlValue()])
    }
}

func main() -> Result<Void, sql.SqlError> {
    let db = sqlite.inMemory()?
    _ = db.execute("CREATE TABLE birds (name TEXT, weight INTEGER CHECK (weight > 0), seen TEXT)")?
    let wren = Bird(name: "wren", weight: 9, seen: .some("2026-12-27"))
    precondition(save(db, [wren, Bird(name: "robin", weight: 18, seen: nil)]) == .ok(2))
    // The second bird is refused, so the first one is not stored either.
    precondition(save(db, [wren, Bird(name: "ghost", weight: 0, seen: nil)]).isErr)
    precondition(sql.queryOne(db, "SELECT count(*) FROM birds") { row in row.intAt(0) } == .ok(2))
    return .ok(())
}
```

The block makes the values of one item, in the order of `columns`. The call returns how many
rows the database stored. Nothing is stored after an error of the block, a row with too few
values, a value that the database refuses, a lost connection or a cancellation. If the connection breaks
at the very end, the error is `.mayBeStored`, [as for every write](#is-the-write-stored).

The items can be an array, a range, a stream or the rows of another query. `insertRows` takes
the next one only when the database has room, so memory does not grow with their number.
The library quotes the names. Write them exactly as the database has them, and add
`schema: "archive"` for a table in another schema. A block with its own error type needs `mapError:`,
as for `withRows`.

PostgreSQL gets the rows with `COPY`, which was 6 to 10 times as fast as one `INSERT` for each
row when we measured it. SQLite, MySQL and `MockSqlDb` get `INSERT` in a transaction, so there `insertRows` is as fast as
`execBatchTransactional`.

| You want to | Call |
| --- | --- |
| Add many new rows to one table, all or none | `insertRows` |
| Run another statement many times, such as `UPDATE`, `DELETE` or `INSERT ... ON CONFLICT` | `sql.execBatchTransactional` |
| Keep the rows before an error | `sql.execBatch` |
| Get the new ids | `executeReturning` |
| Copy inside one database | `execute("INSERT INTO ... SELECT ...")`, so that no row travels |
| Read many rows | [`withRows`](#read-rows-one-at-a-time) |

To change rows that may exist, use `insertRows` into a temporary table, and then one
`INSERT ... SELECT ... ON CONFLICT`. Do both in one `sql.withTransaction`.

#### Move rows to another database

An item of `withRows` can be an error. The `?` in the block passes it on, and then nothing is
stored. If the new database is slow, the old one waits:

```finch
import sql
import sqlite

func move<A: sql.SqlReader, B: sql.SqlExecutor>(from old: A, to new: B) -> Result<Int, sql.SqlError> {
    old.withRows("SELECT name, weight FROM birds", params: []) { rows in
        new.insertRows(rows, into: "birds", columns: ["name", "weight"]) { row in .ok((row?).values) }
    }
}

func main() -> Result<Void, sql.SqlError> {
    let old = sqlite.inMemory()?
    let new = sqlite.inMemory()?
    for db in [old, new] { _ = db.execute("CREATE TABLE birds (name TEXT, weight INTEGER)")? }
    _ = old.execute("INSERT INTO birds VALUES ('wren', 9), ('robin', 18)")?
    precondition(move(from: old, to: new) == .ok(2))
    return .ok(())
}
```

#### Import and export a file

Read a large file in parts, and store each part with `insertRows`. The transaction around the
loop makes all parts one import. For the other direction, `withRows` gives the rows and
`io.withWriter` publishes the file only if the last one arrives:

```finch
import encoding
import fs
import io
import sql
import sqlite
import tempfile

enum ImportError: Debug {
    case database(sql.SqlError)
    case file(io.IOError)
    case csv(encoding.EncodingError)
    case weight(String)
}

func load<DB: sql.SqlExecutor>(_ db: DB, from path: String) -> Result<Int, ImportError> {
    let file = io.File.openReadOnly(path).mapError { e in ImportError.file(e) }?
    let input = file.reader().mapError { e in ImportError.file(e) }?
    let parser = encoding.CsvParser.new()
    return sql.withTransaction(db, mapError: { e in ImportError.database(e) }) { tx in
        var stored = 0
        while true {
            let part = input.read(262_144).mapError { e in ImportError.file(e) }?
            let found = if part.isEmpty { parser.finish() } else { parser.push(bytes: part) }
            let records = found.mapError { e in ImportError.csv(e) }?
            stored += tx.insertRows(records, into: "birds", columns: ["name", "weight"], mapError: { e in ImportError.database(e) }) { record in
                guard let weight = Int.parse(record[1]).ok() else { return .err(.weight(record[1])) }
                return .ok([.text(record[0]), .int(weight)])
            }?
            if part.isEmpty { break }
        }
        return .ok(stored)
    }
}

func record(_ row: sql.SqlRow) -> Result<String, sql.SqlError> {
    let fields = [row.text("name")?, f"{row.int("weight")?}"]
    return encoding.formatCsv([fields]).mapError { e in .decode(f"{e}") }
}

func save<DB: sql.SqlReader>(_ db: DB, to path: String) -> Result<Void, io.IOError> {
    io.withWriter(path, mode: .atomicReplace) { output in
        db.withRows("SELECT name, weight FROM birds ORDER BY weight", params: [], mapError: { e in io.IOError.other(f"{e}") }) { rows in
            for row in rows {
                let line = record(row?).mapError { e in io.IOError.other(f"{e}") }?
                output.writeAll((line + "\r\n").utf8.toArray())?
            }
            return .ok(())
        }
    }
}

func main() -> Result<Void, sql.SqlError> {
    let db = sqlite.inMemory()?
    _ = db.execute("CREATE TABLE birds (name TEXT, weight INTEGER)")?
    _ = db.execute("INSERT INTO birds VALUES ('wren, small', 9), ('robin', 18)")?
    let loaded: Result<Int, fs.FsError> = tempfile.withTempDir { folder in
        let path = folder.childPath("birds.csv")
        precondition(save(db, to: path).isOk)
        return .ok(load(db, from: path).unwrapOr(0))
    }
    precondition(loaded == .ok(2))
    return .ok(())
}
```

#### The connection belongs to the import

Until the last item, nothing else can use the connection, and a transaction is open. On SQLite
other writers wait too. So fetch what is slow first. A call on the same connection or pool from inside the
block returns `.busy` or `.transaction` at once and does not wait.

The block runs on the calling task, one item after the other. If making a row is real work,
let every core do it before:

```finch
import sql

func store<DB: sql.SqlExecutor>(_ db: DB, _ photos: [String]) -> Result<Int, sql.SqlError> {
    let sizes = photos.stream().parMapOrdered { photo in (photo, photo.utf8.count) }
    return db.insertRows(sizes, into: "photos", columns: ["name", "size"]) { photo in .ok([.text(photo.0), .int(photo.1)]) }
}
# func main() {
#     let db = sql.MockSqlDb.create()
#     db.always("INSERT INTO", .exec(rowsAffected: 1, lastInsertId: nil))
#     precondition(store(db, ["a", "bb"]) == .ok(2))
# }
```

The items must be `Send`. A cursor over an open file is not, so read it in parts as above.

**In a transaction** a failed `insertRows` undoes its own rows, and the transaction goes on. PostgreSQL
is different: the transaction has failed, as after every other error there. Put a
`sql.withTransaction` around the import to keep the rest.

#### `COPY` in PostgreSQL

`COPY` is not the same as `INSERT` in every way:

- Values travel as text, and the server reads them as the type of the column. A date, a `numeric`,
  a `uuid`, an array or `jsonb` needs no cast. But nothing is converted, so `.float(3.0)` does not fit an
  `integer` column.
- An error names the row and the column: `invalid input syntax for type double precision: "heavy"
  [COPY birds, line 50000, column weight: "heavy"] (SQLSTATE 22P02)`.
- **Row-level security:** the server refuses `COPY` for a role that the policies apply to. The driver
  returns that error and does not change to `INSERT`. Use `sql.execBatchTransactional`.
- A column that is `GENERATED ALWAYS AS IDENTITY` takes the number that you give, which `INSERT` refuses.
  Leave it out of `columns`, and the server counts.
- Triggers, defaults and constraints work. Rules do not run, and a view needs an `INSTEAD OF INSERT` trigger.
- A name of more than 63 bytes is refused, because the server would cut it.
- After a failed import the rows take space in the table until the next `VACUUM`, although nobody sees them.

### Read rows one at a time

`query` and its helpers build the whole result before you see the first row. For a large
export, or a search that stops early, use `withRows`. It lends the rows to a block while
the database sends them, so memory does not grow with their number:

```finch
import sql
import sqlite

func main() -> Result<Void, sql.SqlError> {
    let db = sqlite.inMemory()?
    _ = db.execBatch("""
        CREATE TABLE birds (name TEXT, weight INTEGER);
        INSERT INTO birds VALUES ('wren', 9), ('robin', 18), ('crow', 510);
        """)?
    let firstHeavy = db.withRows("SELECT name, weight FROM birds", params: []) { rows in
        for row in rows {
            let row = row?
            if (row.int("weight")?) > 10 { return .ok(row.text("name")?) }
        }
        return .ok("none")
    }
    precondition(firstHeavy == .ok("robin"))
    return .ok(())
}
```

The value of the block is the value of the call. When the block ends, the statement ends
too. Rows that you keep stay valid, but `rows` itself gives `.err(.closed)` then.

**Each row is a `Result`.** A database can send 900 rows and then fail, for example on a
division by zero. That error is the last item, and `row?` returns it. Work that you did for
the earlier rows has already happened, so write to something that you can abandon. If the
statement fails before its first row, the block does not run at all.

`tryMap` changes each row, and `tryParMapOrdered` does so on every core. The results come in
the order of the rows. `tryParMap` gives them as they finish:

```finch
import sql
import sqlite

func label(_ row: sql.SqlRow) -> Result<String, sql.SqlError> {
    .ok(f"{row.text("name")?}: {row.int("weight")?} g")
}

func labels<DB: sql.SqlReader>(_ db: DB) -> Result<[String], sql.SqlError> {
    db.withRows("SELECT name, weight FROM birds ORDER BY weight", params: []) { rows in
        var all: [String] = []
        for text in rows.tryParMapOrdered(label) { all = all.appending(text?) }
        return .ok(all)
    }
}

func main() -> Result<Void, sql.SqlError> {
    let db = sqlite.inMemory()?
    _ = db.execBatch("CREATE TABLE birds (name TEXT, weight INTEGER); INSERT INTO birds VALUES ('robin', 18), ('wren', 9)")?
    precondition(labels(db) == .ok(["wren: 9 g", "robin: 18 g"]))
    return .ok(())
}
```

If your loop is slow, the calls wait, then the reading, then the server. Use `limit:` for an
outside limit, such as eight downloads at a time. A plain loop is faster if a row needs
almost no work.

If the block can fail in another way, pass `mapError:` to turn a SQL error into your own
error type. `sql.withTransaction` and `pinned` take it too:

```finch
import sql

enum ExportError: Equatable, Debug {
    case database(sql.SqlError)
    case tooHeavy(String)
}

func check<DB: sql.SqlReader>(_ db: DB) -> Result<Int, ExportError> {
    db.withRows("SELECT name, weight FROM birds", params: [], mapError: { e in ExportError.database(e) }) { rows in
        var count = 0
        for bird in rows.tryMap({ row in .ok((row.text("name")?, row.int("weight")?)) }) {
            let (name, weight) = bird?
            if weight > 500 { return .err(.tooHeavy(name)) }
            count += 1
        }
        return .ok(count)
    }
}

func main() {
    let db = sql.MockSqlDb.create()
    db.inTurn("SELECT name", [.rows(columns: ["name", "weight"], [[.text("wren"), .int(9)], [.text("crow"), .int(510)]])])
    precondition(check(db) == .err(.tooHeavy("crow")))
}
```

#### The connection belongs to the block

Nothing else can use the connection until the block ends. Other tasks wait for it. A second
statement from the block itself, or from a task that it started, would wait forever, so it
returns `.err(.busy(...))` at once. On a pool this is so even if another connection is free,
because four such blocks on a pool of four could otherwise all wait for a fifth one. You can:

- read a group with `query`, and then load what belongs to it,
- or give the second statement **another pool**, which only lends connections for one
  statement at a time.

**Do not wait for a lock inside the block.** Two readers that each hold a connection and
wait for the same lock can stop each other. An in-memory SQLite pool has a database for each
connection, so a second pool sees nothing there.

#### Statements that write

`withRows` is for reading. SQLite and every pool refuse a statement that writes, and it changes
nothing. Use `executeReturning`, which collects the rows. A PostgreSQL or MySQL connection
does not refuse it, and neither does a transaction there. That is useful for one case, more returned
rows than fit into memory. All changes are then made, even if the block stops early. If the
database cannot store them at the end, the call returns that error instead of the result of the block.

#### If the block stops early

A pool reads up to 1 MiB of the rest and otherwise closes the connection, which costs the
next caller a new one. In a transaction, in `pinned` and on a connection of your own, the
driver reads the rest to the end, because closing would lose the transaction and the
session. That can take long, so write a `LIMIT` there. SQLite simply ends the statement.

A slow block costs the server something. PostgreSQL and MySQL keep a snapshot, and a lock on
each table. PostgreSQL also keeps its parallel workers, and `statement_timeout` includes the
time of your block. MySQL closes the connection if it cannot send for `net_write_timeout`,
which is 60 seconds by default. Then the next item is an error. SQLite keeps a snapshot, and
its WAL file grows as long as others write.

---

## SQLite, PostgreSQL & MySQL Drivers

SQLite has no value for a number that is not a number. It stores a `.float` that is NaN as `NULL`,
without an error. A column with `NOT NULL` refuses it.

MySQL `TEXT`, `VARCHAR` and `CHAR` columns arrive as `.text`. `BLOB`,
`VARBINARY` and `BINARY` columns arrive as `.blob` with their bytes unchanged.

Leave the character set of a MySQL session as it is. The driver always sends and expects UTF-8.
After `SET NAMES latin1` the server would read your text as other letters and store those,
without an error.

A statement that is larger than the server's `max_allowed_packet` fails with `.connection` and
the server's code 1153, and the server closes the connection.

MySQL sometimes needs the password itself, for example on an account's first
login after the server starts. With TLS, the driver sends it over the encrypted
connection. Without TLS, it encrypts the password with a key from the server,
but only on a direct TCP connection to a loopback address such as `127.0.0.1`
or `::1`. Nothing proves whose key it is, so any other connection needs
`withTls`, including one through a local proxy.

A PostgreSQL server can also ask for the password itself, with the method `password` in
`pg_hba.conf`. The same rule holds: the driver sends it over TLS or directly to a loopback
address, and otherwise returns `.auth`. The usual method `scram-sha-256` never sends the
password and works without TLS too.

| Module | Key Types | Highlights |
| :--- | :--- | :--- |
| `import sqlite` | `SqliteDb`, `SqliteReader`, `SqlitePool`, `SqliteReadPool` (`Send`) | Native `libsqlite3`, `execBatch`. Every connection checks foreign keys and waits up to five seconds for a lock. File pools also use WAL mode. Opening fails if these cannot be set. Also top-level `sqlite.open(_:)`, `sqlite.inMemory()`, and `sqlite.openPool(_:maxConnections:)`. |
| `import postgres` | `PostgresConfig`, `PostgresConn`, `PostgresPool`, `PostgresReadPool` (`Send`) | PostgreSQL v3.0 wire protocol, 8-byte `SSLRequest` STARTTLS, RFC 5802/7677 `SCRAM-SHA-256`, pipelined Extended Query, SQLSTATE classification, SOCKS5 & HTTP `CONNECT` proxy support. |
| `import mysql` | `MySqlConfig`, `MySqlConn`, `MySqlPool`, `MySqlReadPool` (`Send`) | MySQL v10 binary protocol, `CLIENT_SSL` STARTTLS, `caching_sha2_password` & `mysql_native_password`, prepared binary statements (`COM_STMT_PREPARE`/`EXECUTE`/`CLOSE`), `$1` -> `?` rewriting, SOCKS5 & HTTP `CONNECT` proxy support. |

Pass a bare host and a separate port to `PostgresConfig.connect` and
`MySqlConfig.connect`. With `host: "2001:db8::7"` and `port: 5432`,
`endpoint()` produces `"[2001:db8::7]:5432"`. The SQL and Redis
dialers use the same [host and port rules](ip-and-dns.md) for direct
connections and proxies. A SOCKS5 proxy receives an IP literal as
address bytes and a host name as text for remote resolution.

### Connect with a URL

A hosting service often gives you one URL. `parse` turns it into the usual configuration, which the
`with...` methods can still change:

```finch
import postgres
import process
import sql

func openDatabase() -> Result<postgres.PostgresPool, sql.SqlError> {
    guard let url = process.envVar("DATABASE_URL") else { return .err(.connection("DATABASE_URL is not set")) }
    return .ok(postgres.PostgresPool.create(postgres.PostgresConfig.parse(url)?, maxConnections: 8))
}
```

| | URL | Parameters |
| --- | --- | --- |
| `postgres.PostgresConfig.parse` | `postgres://ada:pw@db.example.com:5432/birds`, also `postgresql://` | `sslmode`, `channel_binding` |
| `mysql.MySqlConfig.parse` | `mysql://ada:pw@db.example.com:3306/birds`, also for MariaDB | `ssl-mode` |
| `redis.RedisConfig.parse` | `redis://ada:pw@cache.example.com:6379/2`, or `rediss://` for TLS | `db`, `protocol` |

You can leave out the port and the path. PostgreSQL then uses the database with the name of the
user, MySQL selects none and Redis uses number 0. The two SQL drivers need a user name.

Write these characters in a name or password with a percent escape: `/` as `%2F`, `?` as `%3F`,
`#` as `%23`, `@` as `%40`, `%` as `%25` and a space as `%20`. `uri.percentEncode` does that.

**A URL never connects with less protection than it asks for.** What a program cannot have is an
error:

| PostgreSQL | MySQL | What happens |
| --- | --- | --- |
| no `sslmode` | no `ssl-mode` | no TLS, as in the rest of the driver |
| `disable` | `DISABLED` | no TLS |
| `verify-full` | `VERIFY_IDENTITY` | TLS, and the certificate and the host name are checked |
| `require`, `verify-ca` | `REQUIRED`, `VERIFY_CA` | **the same full check**, which is stricter than in `psql` and `mysql` |
| `allow`, `prefer` | `PREFERRED` | an error, because these can connect without TLS |

Many services write `sslmode=require` and sign their certificate themselves. The connection then
fails with an error about the certificate. Download the authority's certificate from the service and
add it:

```finch
import connections
import postgres
import sql
import tls

func settings(url: String, serviceCa: String) -> Result<postgres.PostgresConfig, sql.SqlError> {
    let config = postgres.PostgresConfig.parse(url)?
    let trust = tls.TlsClientConfig.defaultWebpki().withRootCaPem(serviceCa)
    return .ok(config.withTls(connections.WireTlsPolicy.verified(serverName: config.host, config: .some(trust))))
}
```

`rediss://` also makes the full check:

```finch
import redis

func openCache(url: String) -> Result<redis.RedisPool, redis.RedisError> {
    return .ok(redis.RedisPool.create(redis.RedisConfig.parse(url)?, maxConnections: 8))
}
```

### Tie the login to the certificate

Some PostgreSQL services hand out a URL with `channel_binding=require`. It works as it is:

```finch
import postgres

func main() {
    let url = "postgresql://ada:pw@db.example.com/birds?sslmode=require&channel_binding=require"
    let config = postgres.PostgresConfig.parse(url)
    precondition(config.map { c in c.channelBinding } == .ok(postgres.ChannelBinding.require))
}
```

TLS trusts every certificate from an authority that you trust. Somebody who gets one for your server's
name could stand in the middle and pass your login on. With channel binding the login covers a
hash of the certificate that the driver saw. The server compares it with its own and refuses the
login if they differ. Without a URL, write `config.withChannelBinding(.require)`.

| `channel_binding` | `ChannelBinding` | What happens |
| --- | --- | --- |
| no value, `prefer` | `.prefer` | The driver uses it if the connection has TLS and the server offers it. If somebody removes the offer, the server notices and refuses |
| `require` | `.require` | The connection fails without TLS, without the offer, or if the server asks for another login. The driver has then sent nothing that depends on the password |
| `disable` | `.disable` | The driver never uses it |

`prefer` protects a login with SCRAM. It does not choose the kind of login. A server that asks for the
password itself gets it over TLS, and so would somebody with such a certificate. Write `require`
if your server offers SCRAM-SHA-256 over TLS, as PostgreSQL does by default since version 14.

Two servers need `channel_binding=disable`:

- One behind a proxy that ends TLS with a certificate of its own and passes the login on to
  PostgreSQL over TLS. That looks the same as an attack, so the login fails with `SCRAM channel binding check
  failed` or `negotiation error`. A pooler that checks the password itself, such as PgBouncer, is not affected.
- One whose certificate has an Ed25519 signature. The [standard](https://www.rfc-editor.org/rfc/rfc5929#section-4)
  defines no hash for it. PostgreSQL offers channel binding all the same, and `psql` cannot log in there either.
  The driver stops with an error, because going on would let anybody avoid the check with such a certificate.

**Reject** `redis://word@host`. `redis-cli` reads the word as the password, and other clients as the
user name. Write `redis://:password@host` or `redis://user:password@host`. A user with an empty password is
`redis://user:@host`.

Unknown parameters, a parameter that appears twice, several hosts and Unix sockets are errors too. The
error says which part is wrong. It never shows the URL, because the password is in there. For the same reason it names an unknown parameter only
if the URL has an `@`, which ends the login:

```finch
import postgres

func main() {
    let url = "postgres://ada:s3/cret@db.example.com/birds"
    let why = "the PostgreSQL URL is not usable: a name or password has one of / ? # @ in it. Write them as %2F %3F %23 %40"
    precondition(postgres.PostgresConfig.parse(url).err() == .some(.connection(why)))
}
```

### Connecting over TLS

Connections are plaintext unless you ask for TLS. Across a network, use
`verified`. It fails if the server has no TLS, or if its certificate comes
from an unknown authority or names another server.

```finch
import connections
import postgres
import tls

func settings(password: String, companyCa: String) -> postgres.PostgresConfig {
    let trust = tls.TlsClientConfig.defaultWebpki().withRootCaPem(companyCa)
    return postgres.PostgresConfig.connect(
        host: "db.example.com", port: 5432, user: "app", password: password, database: "birds"
    ).withTls(connections.WireTlsPolicy.verified(serverName: "db.example.com", config: .some(trust)))
}
```

`MySqlConfig` has the same `withTls`. Leave out `config` if a public authority
signed the certificate. For a server that asks for a client certificate, add
`withClientIdentity(certPem:keyPem:)` to the TLS settings. `WireTlsPolicy.prefer`
continues in plaintext when the server declines, and anyone on the network
between you can cause that.

Redis has no upgrade step, so `RedisConfig.withTls` starts TLS as soon as the
stream is open. Use the server's TLS port, as a `rediss://` URL does. A Redis
server cannot decline TLS, so `prefer` requires it here.

```finch
import connections
import redis

func cache(password: String) -> redis.RedisPool {
    let config = redis.RedisConfig.connect(host: "cache.example.com", port: 6380)
        .withPassword(password)
        .withTls(connections.WireTlsPolicy.verified(serverName: "cache.example.com"))
    return redis.RedisPool.create(config, maxConnections: 8)
}
```

With a proxy, TLS runs through it to the database, so the proxy cannot read
the data. The order of `withDialer` and `withTls` does not matter.

### Reading binary columns

Use `row.blob("photo")` to read a byte array. Use `row.optionalBlob("photo")`
when the column allows SQL `NULL`. An empty file gives you `.some([])` and
a missing value gives you `nil`. A misspelled column name is an error.

PostgreSQL can send a `bytea` column as binary data or as text. The
driver handles both [PostgreSQL text formats](https://www.postgresql.org/docs/current/datatype-binary.html).
For example, `\x00ff` in hex format and `\000\377` in escape format
both give you `[0, 255]`. A binary result already contains the bytes.

MySQL integers of every width become `.int`, with or without a sign, and so
does `YEAR`. Only a `BIGINT UNSIGNED` above `Int.max` becomes `.text`, because
no `Int` can hold it. The id of a new row is then missing: `lastInsertId` is `nil` for an
id above `Int.max` and for a negative one. A `FLOAT` gives the number that you see in the MySQL
client, such as `42.23`. Without parameters the server itself rounds a `FLOAT` to six digits,
so `16777216` arrives as `16777200`. Use `DOUBLE` if that matters. `DATE`, `DATETIME`, `TIMESTAMP`, `TIME`, `DECIMAL` and
`JSON` are `.text`, written as the MySQL client writes them. `BIT` and spatial
values are `.blob`. A type that the driver does not know is a `.decode` error
that names the column.

Control characters in the text of a server's error appear as escapes such as
`\n`, so an error is always one line. It ends with the server's code, such as
`(SQLSTATE 40001)`, `(1213, SQLSTATE 40001)` or `(SQLite error 5)`. The case
tells you what to do next. `.constraint`, `.syntax`, `.transaction`, `.tryAgain`,
`.lockTimeout` and `.server` leave the connection usable. `.server`
covers everything without a case of its own, such as a division by zero, a
missing permission or a statement timeout. After `.connection`,
`.mayBeStored`, `.protocolError` or `.closed` the session is gone. A pool opens a new one for
the next caller.

`.constraint` holds a `Violation` that says which rule refused the row. Decide
with its `sort` and its names, never with the text. The server may translate
that, and it can contain a value that somebody sent:

```finch
import sql
import sqlite

enum SignUpError: Equatable, Debug {
    case nameTaken
    case database(sql.SqlError)
}

func signUp(_ db: sqlite.SqliteDb, name: String) -> Result<Void, SignUpError> {
    match db.execute("INSERT INTO accounts (name) VALUES ($1)", params: [.text(name)]) {
        case .ok(_) => .ok(())
        case let .err(.constraint(broken)) if broken.sort == .unique && broken.columns == ["name"] => .err(.nameTaken)
        case let .err(other) => .err(.database(other))
    }
}

func main() -> Result<Void, sql.SqlError> {
    let db = sqlite.inMemory()?
    _ = db.execute("CREATE TABLE accounts (id INTEGER PRIMARY KEY, name TEXT NOT NULL UNIQUE)")?
    precondition(signUp(db, name: "ada") == .ok(()))
    precondition(signUp(db, name: "ada") == .err(.nameTaken))
    return .ok(())
}
```

Each database tells a different part, and the rest is `nil` or empty:

| `sort` | SQLite | PostgreSQL | MySQL |
| --- | --- | --- | --- |
| `.unique` | `table`, `columns` | `table`, `name` | `table`, `name` |
| `.notNull` | `table`, `columns` | `table`, `columns` | `columns` |
| `.check` | `name` | `table`, `name` | `name` |
| `.foreignKey` | nothing more | `table`, `name` | `table`, `name`, `columns` |

A primary key counts as `.unique`. For a unique index on an expression SQLite
gives the `name` and no columns. MariaDB leaves out the table of a `.unique`.
Everything else, such as a trigger that refuses a row, is `.other`. If your own
code refuses something inside a transaction, return an error type of your own
through `mapError:` instead of a `.constraint`.

Write parameters as `$1` or as `?`. The drivers know the quotes and comments
of their own server and leave them alone, so `'really?'` stays text. Some
PostgreSQL operators contain a `?`. Use `$1` for the parameters of such a
statement, as in `SELECT tags ? $1`. The number of values must fit. Too few and
too many are both a `.syntax` error, because a statement that has lost its
`WHERE` would otherwise change every row.

A column can hold text that is not UTF-8. `query` then returns
`.err(.decode("column 'name' holds text that is not UTF-8"))` and replaces no character. A
PostgreSQL database with the encoding `SQL_ASCII` refuses to send it, which is a `.server`
error. Cast the column to bytes in the query to read it as a blob.
If a write returns such a row, see [Is the write stored?](#is-the-write-stored).

A PostgreSQL type without its own `SqlValue` case, such as `numeric`, a date, an
array or a range, arrives as `.text`, written as the server writes it. The driver
always speaks UTF-8. If a statement changes `client_encoding` to anything else, it
returns an error and the connection closes, because the next text could
be stored as other characters. A cursor that is declared as `BINARY` can return
only text and `bytea`. Other types give a `.decode` error.

`COPY` with `STDIN` or `STDOUT` as the text of a statement is not supported and returns a `.syntax` error. The
connection stays usable, except inside `withRows`, which closes it. The server still runs
the query inside `COPY (...) TO STDOUT`, and stores what that changes. Use
[`insertRows`](#store-many-rows) to store many rows, which is `COPY` too, and `withRows` to read them.

### Who closes a connection?

Finch releases the native connection when the last reference to a
database goes away. If all you need is a local query, open the database and
return the result. Call `db.use` when the connection must close for
every alias at the end of a block. An early error or cancellation also
closes it. Use `sql.withTransaction` to commit or roll back a group of
statements. Connection lifetime alone says nothing about which statements
belong together.

The same `connection.use { ... }` pattern works with `PostgresConn`
and `MySqlConn`. They send the protocol's quit message on return,
including a returned error. On cancellation they close the built-in
transport without waiting for a reply.

### Can tasks share one connection?

Yes. A connection runs one statement at a time and the other tasks wait
their turn, so each task gets the answer to its own query. A task that is
cancelled while it waits has sent nothing, and the connection stays open.

`sql.withTransaction` holds the connection until it has committed or rolled
back. Other tasks wait, for a single statement
as well as for a transaction of their own. The block's argument stands for the
connection during this one transaction. Statements sent through it belong to the
transaction, from the block and from the tasks that it starts. Inside the block
`db` itself returns an error. Do not wait there for a task from outside that needs
the same connection, because it is waiting for you.

A block of [`withRows`](#read-rows-one-at-a-time) also holds the connection. A call on it
from inside that block returns `.err(.busy(...))`.

If a task is cancelled while its statement runs, the rest of the answer
could reach the next caller. `PostgresConn` and `MySqlConn` close for
that reason, and later calls return `.err(.closed)`. A pool opens a new
connection instead. Use a pool to run statements at the same time.
SQLite has no reply that could stay behind, so a `SqliteDb` stays open.

Use a pool like a connection: call `pool.execute`, and pass the pool to
`sql.queryOne` or `sql.withTransaction`. Each operation borrows a connection and releases
the permit for you. Use the argument passed to the transaction block for
**all** its statements, also in child tasks. Inside the block, a call on the pool
or the connection around it returns `.err(.transaction(...))`. It would not be part
of the transaction and could wait forever for the connection you already have.
If you keep the argument after the block has ended, every statement on it returns
the same kind of error, so late work cannot end up in someone else's transaction.
Its `close()` does nothing then. The argument that a pool gives to a transaction
stands for the pool, which is not the block's to close, so there `close()` never
does anything.

This also refuses a task that the block starts in a scope from outside, although that task
could wait until the block has ended. Finch cannot know whether the block waits for the task,
and then neither would ever go on:

```finch
import sql
import sqlite
import tasks

func main() -> Result<Void, sql.SqlError> {
    let pool = sqlite.openPool(":memory:", maxConnections: 2)?
    let count = { () -> Result<Int, sql.SqlError> in
        sql.queryOne(pool, "SELECT 42 AS n") { row in row.int("n") }
    }
    let during = Mutex<Result<Int, sql.SqlError>>(.err(.closed))
    withScope { around in
        let done = sql.withTransaction(pool) { _ in
            let asked = Atomic(0)
            around.spawn {
                let answer = count()
                _ = during.update { _ in answer }
                _ = asked.add(1)
            }
            while asked.read() == 0 { tasks.yieldNow() }
            return .ok(())
        }
        precondition(done == .ok(()))
        // The block has ended. A task that starts here can use the pool.
        around.spawn { precondition(count() == .ok(42)) }
    }
    guard case .err(.transaction(_)) = during.read() else { return .err(.closed) }
    return .ok(())
}
```

Start such a task before or after the block, or give it a second pool. If its statement
belongs to the transaction, use the argument of the block.

`BEGIN` as text works only on a connection that a block keeps for you, such as the
argument of `pinned`, and the block must also end it. Anywhere else other tasks
could join the transaction. The driver asks the server after each statement. If a
transaction is still open, it is rolled back and the call returns
`.err(.transaction(...))` instead of `.ok`. If the call had already failed, you get
its own error. When autocommit is off in MySQL, every statement leaves a
transaction open. A connection of your own allows that, and a pool closes the
connection and says why. The driver does not turn autocommit on by itself, because
that would cost a round trip for each new connection. Session settings
are not reset: `SET`, temporary tables and MySQL's `GET_LOCK` stay on the
connection for the next caller, so set them on a connection of your own.

### When every connection is in use

A call on a pool waits up to 30 seconds for a connection. Tasks get connections in
the order in which they asked. If the time runs out, nothing was sent and the error
says what the connections are used for:

```text
connection is busy: waited 30000 ms for one of 8 connections; in use by SELECT * FROM birds
for 31544 ms, a transaction for 30012 ms
```

This usually means that a block does slow work while it has a connection, or that
the pool is too small. `waitingAtMost` gives the same pool another limit. The limit
covers only the wait until a connection is free. Opening one, with its login, has a
limit of its own, also 30 seconds, which `openingAtMost` changes. Use
`tasks.withTimeout` to limit the statement too:

```finch
import postgres
import sql
import time

func report(_ pool: postgres.PostgresPool) -> Result<sql.QueryResult, sql.SqlError> {
    let patient = pool.waitingAtMost(time.Duration.minutes(2))
    return patient.query("SELECT * FROM birds", params: [])
}
```

Servers close connections that are idle for long, and all of them when they restart.
The pool looks at a connection before it lends it, without waiting, and opens another
one if the server has closed it. A connection can still fail during a statement. You
then get the error, because the pool cannot know whether the server ran the statement.

Two more checks are off by default, because they cost a round trip or a new connection.
`pingingAfterIdle` asks the server for a sign of life before it lends a connection that
nobody used for a while. This finds a server that vanished without a word, for example
behind a firewall. `replacingAfter` replaces old connections, for example so that they
move to a new server behind the same name:

```finch
import postgres
import time

func birds(_ config: postgres.PostgresConfig) -> postgres.PostgresPool {
    postgres.PostgresPool.create(config, maxConnections: 8)
        .pingingAfterIdle(time.Duration.minutes(1))
        .replacingAfter(time.Duration.minutes(30))
}
```

### Transactions inside transactions

A function that needs "all or nothing" calls `sql.withTransaction`, whether its caller has a
transaction or not. Inside another one, the block becomes a savepoint. `.err` undoes only this
block, and the work of `.ok` is stored when the outermost transaction commits:

```finch
import sql
import sqlite

func ship<DB: sql.SqlExecutor>(_ db: DB, order: Int, stock: Int) -> Result<Void, sql.SqlError> {
    sql.withTransaction(db) { tx in
        _ = tx.execute("INSERT INTO shipped VALUES (?)", params: [.int(order)])?
        return if stock > 0 { .ok(()) } else { .err(.server("out of stock")) }
    }
}

func main() -> Result<Void, sql.SqlError> {
    let db = sqlite.inMemory()?
    _ = db.execBatch("CREATE TABLE shipped (id INT); CREATE TABLE late (id INT)")?
    sql.withTransaction(db) { tx in
        ship(tx, order: 1, stock: 5)?
        // This one is undone, and the transaction goes on.
        if ship(tx, order: 2, stock: 0).isErr { _ = tx.execute("INSERT INTO late VALUES (2)")? }
        return .ok(())
    }?
    precondition(sql.queryAll(db, "SELECT id FROM shipped") { row in row.int("id") } == .ok([1]))
    precondition(sql.queryAll(db, "SELECT id FROM late") { row in row.int("id") } == .ok([2]))
    return .ok(())
}
```

If something must follow the commit, such as a mail, ask for `outermost: true`. Inside another
transaction, that returns `.err(.transaction(...))` and does not run the block.

Inside an inner block, use its own argument. The `tx` around it returns
`.err(.transaction(...))` there, as `db` does inside a transaction. Other tasks that hold
`tx` wait until the inner block has ended, so two blocks of one transaction take turns:

```finch
import sql
import sqlite

func main() -> Result<Void, sql.SqlError> {
    let db = sqlite.inMemory()?
    _ = db.execBatch("CREATE TABLE birds (name TEXT)")?
    sql.withTransaction(db) { tx in
        let answers = ["wren", "robin"].parMapOrdered { name in
            sql.withTransaction(tx) { inner in
                precondition(tx.execute("DELETE FROM birds").isErr)
                _ = inner.execute("INSERT INTO birds VALUES (?)", params: [.text(name)])?
                // Only the wren is undone.
                return if name == "wren" { .err(.closed) } else { .ok(name) }
            }
        }
        precondition(answers == [.err(.closed), .ok("robin")])
        return .ok(())
    }?
    let left = sql.queryAll(db, "SELECT name FROM birds") { row in row.text("name") }
    precondition(left == .ok(["robin"]))
    return .ok(())
}
```

### Tests that leave nothing behind

`sql.withRollback` runs a block in a transaction, always undoes it and returns the block's answer.
The code under test can have transactions of its own, also with `outermost: true` or `attempts:`:

```finch
import sql
import sqlite

func addBird<DB: sql.SqlExecutor>(_ db: DB, _ name: String) -> Result<Void, sql.SqlError> {
    sql.withTransaction(db, outermost: true) { tx in
        tx.execute("INSERT INTO birds VALUES (?)", params: [.text(name)]).map { _ in () }
    }
}

func count<DB: sql.SqlReader>(_ db: DB) -> Result<Int, sql.SqlError> {
    sql.queryOne(db, "SELECT count(*) AS n FROM birds") { row in row.int("n") }
}

func main() -> Result<Void, sql.SqlError> {
    let db = sqlite.inMemory()?
    _ = db.execBatch("CREATE TABLE birds (name TEXT)")?
    let seen = sql.withRollback(db) { tx in
        addBird(tx, "wren")?
        return count(tx)
    }
    precondition(seen == .ok(1) && count(db) == .ok(0))
    return .ok(())
}
```

The block receives an `UndoneTransaction` around your database, so the code under test has to accept
any `sql.SqlExecutor`. All of it uses one connection. To test parallel requests, deferred constraints or
`CREATE TABLE` in MySQL, use a database of its own.

### The database can end a transaction

Some errors end the whole transaction and not only the statement: a deadlock in MySQL
(error 1213), `INSERT OR ROLLBACK` or a stopped write in SQLite, and any error in PostgreSQL.
A block that ignores such an error can store nothing any more. Each later statement and the
commit return an error, and the text names the statement that ended the transaction. The case
is that of the cause for `.tryAgain` and `.lockTimeout`, and otherwise `.transaction`. PostgreSQL
can undo a failed statement with the inner block around it, and the outer one goes on. If the block returns an error of its own, you get that one:

```finch
import sql
import sqlite

func main() -> Result<Void, sql.SqlError> {
    let db = sqlite.inMemory()?
    _ = db.execBatch("CREATE TABLE birds (name TEXT UNIQUE); INSERT INTO birds VALUES ('wren')")?
    let result = sql.withTransaction(db) { tx in
        // This error rolls everything back.
        _ = tx.execute("INSERT OR ROLLBACK INTO birds VALUES ('wren')")
        return tx.execute("INSERT INTO birds VALUES ('robin')")
    }
    guard case let .err(.transaction(why)) = result else { return .err(.closed) }
    precondition(why.contains("it ended when this statement failed: INSERT OR ROLLBACK"))
    precondition(sql.queryOne(db, "SELECT count(*) AS n FROM birds") { row in row.int("n") } == .ok(1))
    return .ok(())
}
```

Two cases tell you whether a repeat helps:

- `.tryAgain` is a conflict with another transaction, such as a deadlock. In SQLite, it means
  that another connection wrote after this transaction had read. Run the whole block again
  from the start. The other transaction has usually finished by then.
- `.lockTimeout` means that somebody else kept a lock for the whole wait. Nothing says that the
  lock is free now, so a repeat could wait just as long.

`attempts:` does that repeat for you. It runs the block at most that many times, with a short random
pause in between, and only after `.tryAgain`. Everything in the block can happen more than once, so
return what you need and send the mail after the call:

```finch
import sql
import sqlite

func take<DB: sql.SqlExecutor>(_ db: DB, item: Int) -> Result<Int, sql.SqlError> {
    let left = sql.withTransaction(db, attempts: 3) { tx in
        let left = sql.queryOne(tx, "SELECT n FROM stock WHERE id = ?", params: [.int(item)]) { row in row.int("n") }?
        if left == 0 { return .err(.server("sold out")) }
        _ = tx.execute("UPDATE stock SET n = ? WHERE id = ?", params: [.int(left - 1), .int(item)])?
        return .ok(left - 1)
    }?
    // The work is stored now, once.
    return .ok(left)
}

func main() -> Result<Void, sql.SqlError> {
    let db = sqlite.inMemory()?
    _ = db.execBatch("CREATE TABLE stock (id INT, n INT); INSERT INTO stock VALUES (7, 2)")?
    precondition(take(db, item: 7) == .ok(1))
    return .ok(())
}
```

Such a block is always the outermost, since a database can only repeat a whole transaction. Inside
another one, the call returns `.err(.transaction(...))`. A block with its own error type also passes
`tryAgainAfter:`, which says which of its errors was a conflict.

**Reject** a block that writes to a variable around it, because a repeat would write twice:

```finch,compile_fail
import sql

func names<DB: sql.SqlExecutor>(_ db: DB) -> Result<[String], sql.SqlError> {
    var names: [String] = []
    sql.withTransaction(db, attempts: 3) { tx in
        // error[E0422]: cannot write to captured `var names` from a closure that runs on another task
        names = names.appending("wren")
        return tx.execute("DELETE FROM birds")
    }?
    return .ok(names)
}
```

Neither `.tryAgain` nor `.lockTimeout` says whether the transaction is still open. `sql.withTransaction` finds that out and
rolls back what is left. `BEGIN` and `COMMIT` keep the case of their cause and name the statement
in the text. If the answer to `COMMIT` is lost, the error is `.mayBeStored`, because the
[outcome is unknown](#is-the-write-stored).

A lock timeout in MySQL (error 1205) ends only the statement, unless the server has
`innodb_rollback_on_timeout`. The driver does not guess. After an error in a transaction it
asks the server with one `COM_PING` before the next statement.

`CREATE TABLE` and similar statements commit the transaction in MySQL and MariaDB. As the
last statement of a block that is no error, because everything is stored. A statement after
it is refused, since nothing could undo it. The same rule holds if the block sends `COMMIT`
or `ROLLBACK` as text.

`sql.withTransaction` commits a successful block and attempts a rollback
if the block returns an error. Cancelling a running transaction, or a block
inside it, ends the whole transaction. PostgreSQL and MySQL close the connection for
that. SQLite rolls back, and the connection [stays](#a-cancelled-transaction-in-sqlite).
A surviving alias cannot commit the unfinished work. If the server already received `COMMIT`, a lost reply
can leave the outcome unknown. Check the stored result before retrying.

### Is the write stored?

If `execute`, `executeReturning`, `executeEach` or `insertRows` fails outside a transaction, the error answers
that. The rule is the same for every driver:

| Error | Is the write stored? |
| --- | --- |
| `.stored(why)` | Yes. But a row that it returned could not be read. |
| `.mayBeStored(why)` | Nobody knows. The connection broke after the request was sent and before the whole answer came. |
| Any other | No. |

```finch
import sql

enum Added: Equatable, Debug {
    case yes
    case no(sql.SqlError)
    case unknown(sql.SqlError)
}

func add<DB: sql.SqlExecutor>(_ db: DB, _ name: String) -> Added {
    match db.executeReturning("INSERT INTO birds (name) VALUES (?) RETURNING note", params: [.text(name)]) {
        case .ok(_) | .err(.stored(_)) => .yes
        case let .err(.mayBeStored(why)) => .unknown(.mayBeStored(why))
        case let .err(error) => .no(error)
    }
}

func main() {
    let db = sql.MockSqlDb.create()
    db.inTurn("INSERT", [
        .failure(.stored("column 'note' holds text that is not UTF-8")),
        .failure(.mayBeStored("connection closed by peer")),
        .failure(.syntax("no such table: birds"))
    ])
    precondition(add(db, "Pip") == .yes)
    precondition(add(db, "Wren") == .unknown(.mayBeStored("connection closed by peer")))
    precondition(add(db, "Robin") == .no(.syntax("no such table: birds")))
}
```

Look at the database before you repeat an unknown write. Nothing in the library repeats one: `attempts:`
runs a block again only after `.tryAgain`, and a pool never sends a statement twice.

- The driver does not read the SQL to find out whether it writes. It goes by your call, so a plain
  `SELECT` through `executeReturning` can return these errors too. `query` and `withRows` are for reading,
  and their errors say nothing about writes.
- In `executeEach` the error is about one list of values. Those before it are stored.
- Inside a block of `sql.withTransaction` an error means that the statement is not stored, because only the end of the
  block commits. If the answer to that `COMMIT` is lost, `sql.withTransaction` returns `.mayBeStored`. If the
  `COMMIT` could not be sent, it returns `.connection`, and nothing is stored.
- If a block itself sends `COMMIT` as text, or a statement that commits in MySQL such as `CREATE TABLE`, its errors do not
  tell reliably what is stored.
- In a transaction that you begin with `BEGIN` as text inside `pinned`, a lost answer is always `.mayBeStored`. The driver does not know
  which of your statements ends it.
- A text or a procedure can commit in its middle and fail later. The error is then that of the later part, and what
  was committed before stays. The same holds for MySQL tables without transactions, such as MyISAM.
- SQLite never returns `.stored`. If it cannot return a row, it undoes the write. An
  unknown outcome is possible only if the disk fails while the write is stored. A write that it reports as
  `interrupted` is certainly not stored.
- A timeout of your own says less. `tasks.withTimeout` can return `.expired` just after the
  database has stored the write.
- MySQL and MariaDB refuse to `CALL` a procedure that returns rows, before it runs.

### A cancelled transaction in SQLite

A database in memory ends with its connection. So a cancelled transaction is rolled back, and
the connection stays, alone or in a pool:

```finch
import sql
import sqlite
import tasks
import time

func main() -> Result<Void, sql.SqlError> {
    let pool = sqlite.openPool(":memory:", maxConnections: 1)?
    _ = pool.execBatch("CREATE TABLE birds (name TEXT); INSERT INTO birds VALUES ('Pip')")?
    let ended = tasks.withTimeout(time.Duration.milliseconds(20)) {
        sql.withTransaction(pool) { tx in
            _ = tx.execute("DELETE FROM birds")?
            tasks.sleep(time.Duration.seconds(10))
            return .ok(())
        }
    }
    precondition(ended == .err(.expired))
    let count = sql.queryOne(pool, "SELECT count(*) AS n FROM birds") { row in row.int("n") }?
    precondition(count == 1)
    return .ok(())
}
```

The rollback happens at once and waits for no lock and no other task. If a task that the block
left behind still runs a statement, the rollback follows that statement. Its next statement is
refused.

A pool also keeps such a connection when `replacingAfter` would replace it. Only a rollback that
fails, for example without memory, closes the connection. The call that finds this returns
`.err(.connection(...))`, and a database in memory is then lost. Use a file for data that has to
stay.

### Many tasks write to one SQLite file

SQLite lets one connection write at a time and any number read. The writers of a
`SqlitePool` wait in order, before they borrow a connection. A waiting task uses
no thread, and gives up with `.err(.busy(...))` after the limit of the pool. Reads go
on in the meantime and see the last committed state.

`sql.withTransaction` on a pool takes the write lock at the start, with `BEGIN
IMMEDIATE`. A transaction can therefore read a value and then change it, and
other writers of the pool wait instead of failing. A transaction that only reads
waits with them. For single queries use the pool itself, which never waits for a writer, or
`SqlitePool.openReadOnly`. Keep slow work, such as
an HTTP request, outside the block.

Another pool or process can have the lock too. A write then keeps trying for up to
five seconds and returns `.err(.lockTimeout("database is locked (SQLite error 5)"))`.

Two kinds of work still wait inside SQLite, on a thread: `execBatch`, and a statement
after a `BEGIN` that you wrote yourself.
Do not hold the lock with these while you wait for something else.

### A long SQLite query does not delay other tasks

SQLite runs inside your process, and a statement keeps its thread until it ends. Tasks that
have already run on that thread cannot move away from it. If there are any, a statement that
writes, and a batch, run on a thread of their own. A read begins at once, because most reads
are short. If it takes longer than a millisecond, it stops and begins again on another
thread. A write in a transaction also stays where it is if SQLite can only change a few
rows, for example those with one primary key. That saves two changes of the thread for each
statement, so put small writes that belong together in one `sql.withTransaction`. A trigger, a
pattern such as `LIKE` or a cascading delete makes a write count as a long one.
You do not see any of this in the result.

So a sibling that fails also stops a long statement, and `tasks.withTimeout` limits one:

```finch
import sql
import sqlite
import tasks
import time

func main() -> Result<Void, sql.SqlError> {
    let db = sqlite.inMemory()?
    let endless = "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n) SELECT count(*) AS n FROM n"
    let result = tasks.withTimeout(time.Duration.milliseconds(50)) {
        sql.queryOne(db, endless) { row in row.int("n") }
    }
    guard case .err(.expired) = result else { return .err(.closed) }
    return .ok(())
}
```

Remember that a write that is stopped [ends its transaction](#the-database-can-end-a-transaction).

### The id of a new row in SQLite

`lastInsertId` is the id of the row that this statement inserted. It is `nil` after `UPDATE`
and `DELETE`, and after an insert that added nothing: `INSERT OR IGNORE` for a row that is
there, or `ON CONFLICT ... DO UPDATE` that only changed one. `RETURNING` gives the id in both
cases:

```finch
import sql
import sqlite

func main() -> Result<Void, sql.SqlError> {
    let db = sqlite.inMemory()?
    _ = db.execBatch("CREATE TABLE birds (id INTEGER PRIMARY KEY, name TEXT UNIQUE, seen INT)")?
    let see = "INSERT INTO birds (name, seen) VALUES (?, 1) ON CONFLICT (name) DO UPDATE SET seen = seen + 1"
    precondition((db.execute(see, params: [.text("wren")])?).lastInsertId == .some(1))
    precondition((db.execute(see, params: [.text("wren")])?).lastInsertId.isNone)
    let id = (db.executeReturning(see + " RETURNING id", params: [.text("wren")])?).one { row in row.int("id") }?
    precondition(id == 1)
    return .ok(())
}
```

### Foreign keys in SQLite

SQLite itself leaves foreign keys unchecked. Finch turns the check on for every connection
that can write, also in memory, so a test finds what the file would refuse. To rebuild a
table that others refer to, turn it off first. SQLite ignores this inside a transaction:

```finch
import sql
import sqlite

func main() -> Result<Void, sql.SqlError> {
    let db = sqlite.inMemory()?
    _ = db.execBatch("CREATE TABLE nests (id INTEGER PRIMARY KEY); CREATE TABLE eggs (nest INT REFERENCES nests)")?
    guard case .err(.constraint(_)) = db.execute("INSERT INTO eggs VALUES (7)") else { return .err(.closed) }
    _ = db.execBatch("PRAGMA foreign_keys=OFF")?
    // Rebuild the table here, and then look for rows without a partner.
    let broken = db.query("PRAGMA foreign_key_check", params: [])?
    precondition(broken.rows.isEmpty)
    _ = db.execBatch("PRAGMA foreign_keys=ON")?
    return .ok(())
}
```

In a pool, do this with one connection of your own from `sqlite.open`.

### One SQLite statement or a batch

Use `db.execute`, `db.executeReturning` or `db.query` for a single statement.
Bind values through `params:`. To run several statements of your own
without parameters, use `db.execBatch`. Add a transaction if the batch
must succeed or fail as a unit.

```finch
import sql
import sqlite

func seed(_ db: sqlite.SqliteDb) -> Result<Int, sql.SqlError> {
    let _ = db.execBatch("CREATE TABLE birds (name TEXT); INSERT INTO birds VALUES ('wren');")?
    let _ = db.execute("INSERT INTO birds VALUES (?)", params: [.text("finch")])?
    return sql.queryOne(db, "SELECT count(*) AS total FROM birds", decodeRow: { row in
        row.int("total")
    })
}

func main() -> Result<Void, sql.SqlError> {
    let db = sqlite.inMemory()?
    let total = db.use { connection in seed(connection) }?
    precondition(db.isClosed())
    precondition(total == 2)
    return .ok(())
}
```

**Reject** `db.execute("DELETE FROM birds; SELECT 1", params: [])`.
A second statement returns `.err(.syntax(...))` before the deletion runs,
even with no bound parameters. A semicolon inside a quoted value, a comment
or a trigger body belongs to the original statement.

---

## Redis RESP2/RESP3 Client & Pool (`import redis`)

Use `redis.parseResp` to read one RESP2 or RESP3 value from a buffer.
On success it returns the offset immediately after the value. Keep any
remaining bytes for the next call. A partial frame returns `.incomplete`.
A malformed frame returns `.invalid`. RESP3 doubles preserve the sign of
zero. For example, `redis.formatDouble(-0.0)` returns `"-0"` and
`redis.encodeResp(.double(-0.0))` writes `,-0` followed by CRLF.

```finch
import redis

let value: redis.RespValue = .array([.integer(7), .boolean(true)])
let wire = "*2\r\n:7\r\n#t\r\n".utf8.toArray()
precondition(redis.encodeResp(value) == .ok(wire))
precondition(redis.parseResp(wire.removingLast(), from: 0) == .incomplete)
precondition(redis.parseResp(wire, from: 0) == .complete(value, wire.count))
```

Parsing a supplied buffer, encoding, comparing and displaying values use
heap storage for nested aggregates. `redis.readValue(from:)` reads one value from a
`connections.WireStream`, across many reads if necessary. A peer can leave at most 64
aggregates unfinished. One more returns a protocol error.

Use `KvStore` for the same operations against `InMemoryKvStore` and a
real server. `RedisConn` supports authentication, database selection,
RESP3 negotiation and single-roundtrip pipelines. Share a `RedisPool`
across tasks. Its dialer can use TCP, SOCKS5, HTTP `CONNECT` or an
in-memory transport.

```finch
import redis

func bumpCounter<K: redis.KvStore>(_ store: K, key: String) -> Result<Int, redis.RedisError> {
    return store.incrBy(key, by: 1)
}
```

### Values that are not text

A Redis value can hold any bytes, such as compressed data. `get` and the other methods read
text. If a value is not UTF-8, they return `.err(.typeMismatch(...))`, and the connection goes
on as usual. `getBytes` reads every value as bytes, and `set` and `setEx` take `bytes:`:

```finch
import redis

func main() -> Result<Void, redis.RedisError> {
    let store = redis.InMemoryKvStore.create()
    let packed: [UInt8] = [255, 0, 65]
    store.set("photo", bytes: packed)?
    precondition(store.getBytes("photo")? == .some(packed))
    guard case .err(.typeMismatch(_)) = store.get("photo") else { return .err(.closed) }
    // Text has bytes too.
    store.set("name", value: "wren")?
    precondition(store.getBytes("name")? == .some("wren".utf8.toArray()))
    return .ok(())
}
```

For other commands, give `command` or `pipeline` its `arguments:`. Each is `.text` or `.bytes`.
In a reply, a string that is not UTF-8 is `RespValue.bytes`, wherever it stands: in an array, as the
key of a map, or among the replies of a pipeline. `asBytes()` reads it, and also the bytes of
text. `asText()` returns nil for it:

```finch
import redis

/// Copies a key of any type.
func copy<K: redis.KvStore>(_ store: K, from old: String, to new: String) -> Result<Void, redis.RedisError> {
    guard let dump = (store.command(["DUMP", old])?).asBytes() else { return .err(.typeMismatch(f"there is no {old}")) }
    _ = store.command(arguments: [.text("RESTORE"), .text(new), .text("0"), .bytes(dump)])?
    return .ok(())
}
```

An error of the server is always text. Bytes in it that are not UTF-8 become `\u{FFFD}`.

For one owned connection, `conn.use { ... }` closes the connection on
return, error or cancellation. With a `RedisPool`, call `pool.get`,
`pool.set` or `pool.pipeline` directly. When several calls need the same
connection, borrow it with `pool.withConnection`. Return the result you need and
not the connection, which returns an error after the block. Inside the block the pool
itself returns `.err(.unsupported(...))` at once, because it could wait for the
connection that the block has.

```finch
import redis

func countVisits(_ pool: redis.RedisPool, page: String) -> Result<Int, redis.RedisError> {
    pool.withConnection { connection in
        let _ = connection.incrBy(page, by: 1)?
        return connection.incrBy("visits", by: 1)
    }
}
```

This keeps both calls on one connection. Other clients may still run
between them. Cancellation discards that connection so the next borrower
cannot receive a partial reply. The same is true for a `RedisConn` that
several tasks share: they take turns, and a command that is cancelled
halfway closes it.

A `RedisConn` refuses `MULTI` and `WATCH` on their own, because the next command of
another task would become part of the transaction. Send the whole transaction with one
`pipeline`, or take the connection for a block with `hold`:

```finch
import redis

/// Doubles a number. Returns false if somebody else changed it in the meantime.
func double(_ db: redis.RedisConn, key: String) -> Result<Bool, redis.RedisError> {
    db.hold { held in
        _ = held.command(["WATCH", key])?
        let before = redis.parseDecimal(held.get(key)? ?? "0") ?? 0
        let replies = held.pipeline([["MULTI"], ["SET", key, f"{before * 2}"], ["EXEC"]])?
        return .ok(!replies[2].isNull())
    }
}
```

`pool.withConnection` gives its block a connection that works like `held` here.
`SELECT` and other settings are allowed on a `RedisConn`. They apply to every task that
shares it.

Some commands change the connection that sends them. A pool could run the
next command on another one, so `pool.command` returns
`.err(.unsupported(...))` for them and sends nothing:

| Command | Use instead |
| --- | --- |
| `MULTI`, `EXEC`, `DISCARD` | One `pool.pipeline` with the whole transaction, or `withConnection` |
| `WATCH`, `UNWATCH` | `withConnection` for the watch and its transaction |
| `SELECT`, `AUTH`, `HELLO` | `RedisConfig`, or `withConnection` |
| `RESET`, `QUIT`, `READONLY`, `READWRITE`, `ASKING`, `SCRIPT DEBUG`, `HIMPORT` except `HIMPORT SET`, and `CLIENT` with `SETNAME`, `SETINFO`, `TRACKING`, `CACHING`, `NO-EVICT`, `NO-TOUCH`, `CAPA` or `IMPORT-SOURCE` | `withConnection` |

After `withConnection` the pool keeps the connection only if it is as it
was before. It closes one with an open transaction, a watched key or a
changed setting. A transaction that the block left open is a mistake: its commands
are dropped, and the call returns `.err(.transaction(...))`.

To hear the messages of a channel, use [`withMessages`](listening.md) on the pool, and send
them with `publish`.

`SUBSCRIBE` and its variants, `MONITOR`, `SYNC`, `PSYNC`, `REPLCONF` and
`CLIENT REPLY` do not answer with one reply. `RedisConn` and `RedisPool` refuse
them too. Dial with `config.dialer.dial(config.endpoint())` and pass the stream to
`redis.redisHandshake(_:config:)`, which starts TLS and logs in. Read each message with
`redis.readValue(from:)` from the stream that it returns.

```finch
import redis

func rename(_ pool: redis.RedisPool, from old: String, to new: String) -> Result<[redis.RespValue], redis.RedisError> {
    pool.pipeline([["MULTI"], ["RENAME", old, new], ["SET", "renamed", new], ["EXEC"]])
}
```

A call waits up to 30 seconds for a connection and then returns `.err(.busy(...))`. The
text says what each connection is used for: the name of the command, or the text that you
pass as `withConnection(for: "...")`. `waitingAtMost(_:)` returns the pool with
another limit. The pool replaces a connection that the server closed while it was idle.
`openingAtMost`, `pingingAfterIdle` and `replacingAfter` work as they do for a SQL pool.

Calling `pool.close()` shuts the pool down
for everyone. It drains idle connections and prevents new checkouts.

### Writing a protocol test

Let the scripted server send each reply after it has read the request. A client on
`connections.Link` closes a connection when more than one reply has arrived.

`connections.WireStream`, `connections.WireListener` and `connections.MemoryListener` have
`.use` blocks. Dropping
the last writer of a built-in memory pair also signals end of stream
after the peer drains the queued bytes. A custom transport's `close`
callback can run on ordinary returns. Put an owned socket's `.use`
around the adapter when cancellation must also close that socket.
