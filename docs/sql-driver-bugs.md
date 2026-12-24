# SQL driver bugs

**Status** — A record of what was found at `427e241a`. Many of these were fixed
later in December 2026. The list has not been checked again since.

These were found while writing [the RFC on reading rows](rfcs/open/streaming-queries.md)
and are independent of it. Every program ran on macOS arm64 with the compiler
at `427e241a` on 2026-12-22. The results are what it printed. The servers were
fresh PostgreSQL 17 and MySQL 8.4 containers with a throwaway password.

| Bug | Drivers |
| --- | --- |
| [A pool misjudges its connections](#a-pool-misjudges-its-connections) | PostgreSQL seen, shared code |
| [Tasks that share a connection hang](#tasks-that-share-a-connection-hang) | PostgreSQL, MySQL |
| [MySQL values are wrong or fail](#mysql-values-are-wrong-or-fail) | MySQL |
| [A cancelled query runs to its end](#a-cancelled-query-runs-to-its-end) | SQLite |
| [A transaction waits for its own pool](#a-transaction-waits-for-its-own-pool) | all pools |

## A pool misjudges its connections

`poolWithConnection` looks at the error a block returned. Two kinds of error
mislead it.

```finch,no_run
import postgres
import sql
import tasks
import time

func one<DB: sql.SqlExecutor>(_ db: DB, _ text: String) -> Result<Int, sql.SqlError> {
    sql.queryOne(db, text) { row in row.int("n") }
}

func main() -> Result<Void, sql.SqlError> {
    let config = postgres.PostgresConfig.connect(host: "127.0.0.1", port: 55432, user: "postgres", password: "rowstest", database: "postgres")
    let pool = postgres.PostgresPool.create(config, maxConnections: 1)
    print(f"{one(pool, "SELECT 1 / 0 AS n")!r}")
    print(f"evicted {pool.evictedCount()}")

    let admin = postgres.PostgresConn.connect(config)?
    _ = sql.exec(admin, "SET statement_timeout = 100")?
    print(f"{one(admin, "SELECT 1 AS n FROM pg_sleep(1)")!r}")

    let ended = sql.withTransaction(pool, body: { tx in
        let pid = one(tx, "SELECT pg_backend_pid() AS n")?
        _ = admin.query(f"SELECT pg_terminate_backend({pid})", params: [])?
        tasks.sleep(time.Duration.milliseconds(200))
        return .ok(1)
    })
    print(f"{ended!r}")
    print(f"evicted {pool.evictedCount()}, next {one(pool, "SELECT 7 AS n")!r}")
    return .ok(())
}
```

```text
err(SqlError.protocolError("SQLSTATE 22012: division by zero"))
evicted 1
err(SqlError.connection("canceling statement due to statement timeout"))
err(SqlError.transaction("COMMIT failed: connection error: connection closed by peer"))
evicted 1, next err(SqlError.connection("connection closed by peer"))
```

- Division by zero and a statement timeout leave the connection healthy. They
  are reported as `.protocolError` and `.connection`, so the pool evicts it.
- A connection that breaks at `COMMIT` is reported as `.transaction`. The pool
  keeps it, and the next caller gets the error.

*Expected:* no eviction for the first two, and `ok(7)` at the end. The driver
should classify errors by SQLSTATE and close a broken connection. The pool
should ask the connection.

## Tasks that share a connection hang

`PostgresConn` and `MySqlConn` may be shared, but nothing makes their exchanges
take turns. Replies reach the wrong task. `SqliteDb` does take turns.

```finch,no_run
import postgres
import sql
import tasks
import time

// Eight tasks use one connection. Each asks for its own number.
func one(_ db: postgres.PostgresConn, _ n: Int) -> Result<Int, sql.SqlError> {
    sql.queryOne(db, f"SELECT max({n}) AS n FROM generate_series(1, {n * 1000})") { row in row.int("n") }
}

func main() -> Result<Void, sql.SqlError> {
    let db = postgres.PostgresConn.connect(postgres.PostgresConfig.connect(host: "127.0.0.1", port: 55432, user: "postgres", password: "rowstest", database: "postgres"))?
    let numbers = [1, 2, 3, 4, 5, 6, 7, 8]
    let result = tasks.withTimeout(time.Duration.seconds(5)) { () -> Result<[Result<Int, sql.SqlError>], Never> in
        .ok(numbers.parMapOrdered(limit: 8) { n in one(db, n) })
    }
    print(if case let .ok(values) = result { f"{values!r}" } else { "expired after 5 s" })
    return .ok(())
}
```

```text
expired after 5 s
```

The same program with `mysql.MySqlConn` and `SELECT {n} AS n, SLEEP(0.05) AS s`
also expired. Both did so in two of two runs. Two PostgreSQL tasks with short
queries happened to work.

*Expected:* the numbers 1 to 8, each as `ok`.

## MySQL values are wrong or fail

```finch,no_run
import mysql
import sql

func connect() -> Result<mysql.MySqlConn, sql.SqlError> {
    mysql.MySqlConn.connect(mysql.MySqlConfig.connect(host: "127.0.0.1", port: 53306, user: "root", password: "rowstest", database: "rows"))
}

func show(_ text: String) -> Result<Void, sql.SqlError> {
    match (connect()?).query(text, params: []) {
        case let .ok(result) => print(f"{result.rows[0].values!r}")
        case let .err(e) => print(f"{e!r}")
    }
    return .ok(())
}

func main() -> Result<Void, sql.SqlError> {
    let db = connect()?
    _ = sql.exec(db, "CREATE TABLE IF NOT EXISTS m (a MEDIUMINT, y YEAR)")?
    _ = sql.exec(db, "DELETE FROM m")?
    _ = sql.exec(db, "INSERT INTO m VALUES (5, 2026)")?
    show("SELECT CAST('2026-12-22' AS DATE)")?
    show("SELECT CAST('2026-12-22 10:11:12' AS DATETIME)")?
    show("SELECT CAST(18446744073709551615 AS UNSIGNED)")?
    show("SELECT a FROM m")?
    show("SELECT y FROM m")?
    show("SELECT LENGTH(REPEAT('x', 17000000))")?
    show("SELECT REPEAT('x', 17000000)")?
    return .ok(())
}
```

```text
[SqlValue.text("\u{fffd}\u{7}\u{c}\u{16}")]
[SqlValue.text("\u{fffd}\u{7}\u{c}\u{16}\n\u{b}\u{c}")]
[SqlValue.int(-1)]
SqlError.protocolError("truncated mysql len-enc bytes")
SqlError.protocolError("truncated mysql len-enc bytes")
[SqlValue.int(17000000)]
SqlError.protocolError("truncated mysql len-enc bytes")
```

The first character of the two dates prints as U+FFFD. It is written as an
escape here.

- `DATE` and `DATETIME` arrive in binary form and are read as text.
- An unsigned `BIGINT` above `Int.max` becomes negative. It should be an error or
  another value, never a wrong number.
- `MEDIUMINT` has 4 bytes and `YEAR` has 2. The decoder expects other lengths.
- A value of 16 MiB or more is split over several packets, which `readPacket`
  does not join.

*Expected:* the date, the date and time, no negative number, `5`, `2026` and a
long string.

## A cancelled query runs to its end

```finch
import sql
import sqlite
import tasks
import time
import trace

func count(_ db: sqlite.SqliteDb) -> Result<Int, sql.SqlError> {
    let text = "WITH RECURSIVE c(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM c WHERE n < 30000000) SELECT count(*) AS n FROM c"
    return sql.queryOne(db, text) { row in row.int("n") }
}

func fail() -> Result<Int, sql.SqlError> {
    tasks.sleep(time.Duration.milliseconds(50))
    return .err(.closed)
}

func both(_ db: sqlite.SqliteDb) -> Result<Int, sql.SqlError> {
    par let slow = count(db)
    par let bad = fail()
    return .ok(bad? + slow?)
}

func main() -> Result<Void, sql.SqlError> {
    let db = sqlite.inMemory()?
    let start = trace.Instant.now()
    let result = both(db)
    print(f"{result!r} after {trace.Instant.now().elapsed(since: start).asMilliseconds()} ms")
    return .ok(())
}
```

```text
err(SqlError.closed) after 2013 ms
```

*Expected:* about 50 ms. The progress handler checks the deadline and not
cancellation.

## A transaction waits for its own pool

```finch
import sql
import sqlite
import tasks
import time

func nested(_ pool: sqlite.SqlitePool) -> Result<Int, sql.SqlError> {
    sql.withTransaction(pool, body: { _ in
        sql.queryOne(pool, "SELECT 1 AS n") { row in row.int("n") }
    })
}

func main() -> Result<Void, sql.SqlError> {
    let pool = sqlite.openPool(":memory:", maxConnections: 1)?
    let result = tasks.withTimeout(time.Duration.milliseconds(500)) { nested(pool) }
    match result {
        case .err(.expired) => print("expired")
        case _ => print("finished")
    }
    return .ok(())
}
```

```text
expired
```

Without the deadline it waits forever. *Expected:* an error at once. The RFC
proposes `SqlError.busy`.
