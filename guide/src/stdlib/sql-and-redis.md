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

Finch provides one **database-agnostic `SqlExecutor` trait** (`sql`) implemented identically by **`sqlite`** (native `libsqlite3`), **`postgres`** (pure-Finch PostgreSQL v3.0 wire protocol with SCRAM-SHA-256 & STARTTLS), **`mysql`** (pure-Finch MySQL v10 prepared binary protocol with `caching_sha2_password` & `CLIENT_SSL` STARTTLS), and **`MockSqlDb`**—alongside a pure-Finch RESP2/RESP3 **`redis`** client and `KvStore` trait. PostgreSQL, MySQL and Redis can connect directly, through a SOCKS5 or HTTP `CONNECT` proxy, or in memory for tests. All of them share connections between tasks by the same rules, which come from one module. To add a client for another server, read [Writing a driver](writing-a-driver.md).

---

## Database-Agnostic SQL (`import sql`)

| API | Description |
| :--- | :--- |
| `SqlExecutor` | Core trait implemented by `SqliteDb`, `SqlitePool`, `PostgresConn`, `PostgresPool`, `MySqlConn`, `MySqlPool`, and `MockSqlDb`. |
| `SqlPool<D>`, `SqlDriver` | The pool behind `PostgresPool` and `MySqlPool`, and what a driver tells it. See [Writing a driver](writing-a-driver.md#drivers-for-sql). |
| `SqlValue`, `ToSqlValue`, `SqlRow`, `QueryResult`, `ExecOutcome`, `SqlError` | Typed SQL values, named/indexed row getters (`row.int("id")`, `row.text("name")`), and normalized errors (`.constraint`, `.syntax`, `.transaction`, `.server`, `.connection`). |
| `SqlDialect` & `rewritePlaceholders` | Quote- and comment-aware placeholder rewriting between `$1, $2` and `?` across PostgreSQL, MySQL, and SQLite. |
| `sql.exec`, `sql.execBatch`, `sql.execBatchTransactional` | Single and batched statement execution on any `DB: sql.SqlExecutor`. `execBatch` and `execBatchTransactional` return `Result<Int, SqlError>` (total `rowsAffected`; `.ok(0)` without contacting `db` for an empty batch). |
| `sql.queryAll`, `sql.queryOne`, `sql.queryOptional`, `sql.withTransaction` | Generic helpers that work unchanged on any `DB: sql.SqlExecutor` (automatically pinning a single pool connection across transactions). |
| `sql.decodeRow`, `SqlRow.decode()`, `sql.queryOneDecoded`, `sql.queryAllDecoded` | Synthesized `Decode` row mapping: matches exact column names first, then `camelCase` → `snake_case` (plus case-insensitive fallback), and accepts both SQL `Bool` and integer `0`/`1` (non-zero = `true`) for `Bool` fields, mapping `NULL` to `nil` for optionals and honoring declared field defaults. |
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

func findUser<DB: sql.SqlExecutor>(_ db: DB, id: Int) -> Result<User?, sql.SqlError> {
    return sql.queryOptional(
        db,
        "SELECT id, name FROM users WHERE id = $1",
        params: [.int(id)],
        decodeRow: decodeUser
    )
}
```

### Batched Execution & Synthesized `Decode`

Instead of writing manual `decodeRow` closures for every query, derive `Decode` on your struct and use `sql.decodeRow`, `row.decode()`, `sql.queryOneDecoded`, or `sql.queryAllDecoded`. Pair them with `sql.execBatch` (or `sql.execBatchTransactional`, which wraps the batch in `sql.withTransaction` and rolls back on failure):

```finch,ignore
pub func execBatch<DB: SqlExecutor>(_ db: DB, _ query: String, batch paramsList: [[SqlValue]]) -> Result<Int, SqlError>
pub func execBatchTransactional<DB: SqlExecutor>(_ db: DB, _ query: String, batch paramsList: [[SqlValue]]) -> Result<Int, SqlError>
pub func decodeRow<T: Decode>(_ row: SqlRow) -> Result<T, SqlError>
pub func queryOneDecoded<T: Decode, DB: SqlExecutor>(_ db: DB, _ query: String, params: [SqlValue] = []) -> Result<T, SqlError>
pub func queryAllDecoded<T: Decode, DB: SqlExecutor>(_ db: DB, _ query: String, params: [SqlValue] = []) -> Result<[T], SqlError>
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
    db.expectExec("INSERT INTO crawl", rowsAffected: 1, lastInsertId: .some(1))
    db.expectExec("INSERT INTO crawl", rowsAffected: 1, lastInsertId: .some(2))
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
    db.expectQuery(
        "SELECT * FROM crawl WHERE id = $1",
        columns: ["id", "local_path", "is_cached", "note", "retries"],
        rows: [[.int(7), .text("/index.html"), .int(1), .text("ok"), .int(5)]]
    )
    let one: Result<CrawlRecord, sql.SqlError> = sql.queryOneDecoded(
        db,
        "SELECT * FROM crawl WHERE id = $1",
        params: [.int(7)]
    )
    assert(one == .ok(CrawlRecord(id: 7, localPath: "/index.html", isCached: true, note: .some("ok"), retries: 5)))

    db.expectQuery(
        "SELECT * FROM crawl",
        columns: ["id", "local_path", "is_cached", "note"],
        rows: [
            [.int(1), .text("/a"), .int(0), .nullValue],
            [.int(2), .text("/b"), .int(1), .text("hit")],
        ]
    )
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

---

## SQLite, PostgreSQL & MySQL Drivers

MySQL `TEXT`, `VARCHAR` and `CHAR` columns arrive as `.text`. `BLOB`,
`VARBINARY` and `BINARY` columns arrive as `.blob` with their bytes unchanged.

MySQL sometimes needs the password itself, for example on an account's first
login after the server starts. With TLS, the driver sends it over the encrypted
connection. Without TLS, it encrypts the password with a key from the server,
but only on a direct TCP connection to a loopback address such as `127.0.0.1`
or `::1`. Nothing proves whose key it is, so any other connection needs
`withTls`, including one through a local proxy.

| Module | Key Types | Highlights |
| :--- | :--- | :--- |
| `import sqlite` | `SqliteDb`, `SqlitePool` (`Send`) | Native `libsqlite3`, `execBatch`, nested `withSavepoint`. File pools use WAL mode, a five second busy timeout and foreign key checks, and opening fails if these cannot be set. Also top-level `sqlite.open(_:)`, `sqlite.inMemory()`, and `sqlite.openPool(_:maxConnections:)`. |
| `import postgres` | `PostgresConfig`, `PostgresConn`, `PostgresPool` (`Send`) | PostgreSQL v3.0 wire protocol, 8-byte `SSLRequest` STARTTLS, RFC 5802/7677 `SCRAM-SHA-256`, pipelined Extended Query, SQLSTATE classification, SOCKS5 & HTTP `CONNECT` proxy support. |
| `import mysql` | `MySqlConfig`, `MySqlConn`, `MySqlPool` (`Send`) | MySQL v10 binary protocol, `CLIENT_SSL` STARTTLS, `caching_sha2_password` & `mysql_native_password`, prepared binary statements (`COM_STMT_PREPARE`/`EXECUTE`/`CLOSE`), `$1` -> `?` rewriting, SOCKS5 & HTTP `CONNECT` proxy support. |

Pass a bare host and a separate port to `PostgresConfig.connect` and
`MySqlConfig.connect`. With `host: "2001:db8::7"` and `port: 5432`,
`endpoint()` produces `"[2001:db8::7]:5432"`. The SQL and Redis
dialers use the same [host and port rules](ip-and-dns.md) for direct
connections and proxies. A SOCKS5 proxy receives an IP literal as
address bytes and a host name as text for remote resolution.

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

Redis has no upgrade step, so its dialer starts TLS as soon as it connects.
Point it at the server's TLS port, as a `rediss://` address does.

```finch
import connections
import redis

func cache(password: String) -> redis.RedisPool {
    let dialer = connections.WireDialer.tcp().withTls(serverName: "cache.example.com")
    return redis.RedisPool.create("cache.example.com:6380",
        options: redis.RedisOptions().withPassword(password), dialer: dialer, maxConnections: 8)
}
```

With a proxy, TLS runs through it to the database, so the proxy cannot read
the data. For Redis, add the proxies to the dialer first and call `withTls` last.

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
no `Int` can hold it. `DATE`, `DATETIME`, `TIMESTAMP`, `TIME`, `DECIMAL` and
`JSON` are `.text`, written as the MySQL client writes them. `BIT` and spatial
values are `.blob`. A type that the driver does not know is a `.decode` error
that names the column.

Control characters in the text of a server's error appear as escapes such as
`\n`, so an error is always one line. It ends with the server's code, such as
`(SQLSTATE 40001)`, `(1213, SQLSTATE 40001)` or `(SQLite error 5)`. The case
tells you what to do next. `.constraint`, `.syntax`, `.transaction` and
`.server` are about this statement, and the connection stays usable. `.server`
covers everything without a case of its own, such as a division by zero, a
missing permission or a statement timeout. After `.connection`,
`.protocolError` or `.closed` the session is gone. A pool opens a new one for
the next caller.

Write parameters as `$1` or as `?`. The drivers know the quotes and comments
of their own server and leave them alone, so `'really?'` stays text. Some
PostgreSQL operators contain a `?`. Use `$1` for the parameters of such a
statement, as in `SELECT tags ? $1`.

A column can hold text that is not UTF-8, for example in a PostgreSQL
database with the encoding `SQL_ASCII`. Every driver then returns
`.err(.decode("column 'name' holds text that is not UTF-8"))` and changes
nothing. Cast the column to bytes in the query to read it as a blob.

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
back, and so does a SQLite savepoint. Other tasks wait, for a single statement
as well as for a transaction of their own. The block's argument stands for the
connection during this one transaction. Statements sent through it belong to the
transaction, from the block and from the tasks that it starts. Inside the block
`db` itself returns an error. Do not wait there for a task from outside that needs
the same connection, because it is waiting for you.

If a task is cancelled while its statement runs, the rest of the answer
could reach the next caller. `PostgresConn` and `MySqlConn` close for
that reason, and later calls return `.err(.closed)`. A pool opens a new
connection instead. Use a pool to run statements at the same time.

For a pool, pass the pool straight to `sql.queryOne`, `sql.exec` or
`sql.withTransaction`. Each operation borrows a connection and releases
the permit for you. Use the argument passed to the transaction block for
**all** its statements, also in child tasks. Inside the block, a call on the pool
or the connection around it returns `.err(.transaction(...))`. It would not be part
of the transaction and could wait forever for the connection you already have.
If you keep the argument after the block has ended, every statement on it returns
the same kind of error, so late work cannot end up in someone else's transaction.
Its `close()` does nothing then. The argument that a pool gives to a transaction
stands for the pool, which is not the block's to close, so there `close()` never
does anything.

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
pool is busy: waited 30000 ms for one of 8 connections; in use by SELECT * FROM birds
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

func report(_ pool: postgres.PostgresPool) -> Result<sql.QueryResult, sql.SqlError> {
    let patient = pool.waitingAtMost(milliseconds: 120_000)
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

func birds(_ config: postgres.PostgresConfig) -> postgres.PostgresPool {
    postgres.PostgresPool.create(config, maxConnections: 8)
        .pingingAfterIdle(milliseconds: 60_000)
        .replacingAfter(milliseconds: 1_800_000)
}
```

### Transactions do not nest

A second `sql.withTransaction` on a connection that
already has one returns `.err(.transaction(...))`, because its `COMMIT` would
end the outer one. Use `withSavepoint` for that in SQLite. In
PostgreSQL a transaction with a failed statement cannot commit, so
`withTransaction` reports an error even if the block ignored that failure.

`sql.withTransaction` commits a successful block and attempts a rollback
if the block returns an error. Cancelling a running transaction or SQLite
savepoint discards the connection. A surviving alias cannot commit the
unfinished work. If the server already received `COMMIT`, a lost reply
can leave the outcome unknown. Check the stored result before retrying.

### Many tasks write to one SQLite file

SQLite lets one connection write at a time and any number read. The writers of a
`SqlitePool` wait in order, before they borrow a connection. A waiting task uses
no thread, and gives up with `.err(.busy(...))` after the limit of the pool. Reads go
on in the meantime and see the last committed state.

`sql.withTransaction` on a pool takes the write lock at the start, with `BEGIN
IMMEDIATE`. A transaction can therefore read a value and then change it, and
other writers of the pool wait instead of failing. A transaction that only reads
waits with them. Use `SqlitePool.openReadOnly` for those. Keep slow work, such as
an HTTP request, outside the block.

Another pool or process can have the lock too. A write then keeps trying for up to
five seconds and returns `.err(.server("database is locked (SQLite error 5)"))`.
From `withTransaction` it is a `.transaction` error.

Three kinds of work still wait inside SQLite, on a thread: `execBatch`, a statement
after a `BEGIN` that you wrote yourself, and a savepoint outside a transaction.
Do not hold the lock with these while you wait for something else.

### A long SQLite query delays some other tasks

SQLite runs inside your process, on the thread that the task is using. New
tasks move to another thread at once. A task that has already run stays with
its thread, so if it wakes there during the query, it continues only when the
query ends. Usually this affects a few tasks. On a busy machine it can affect
all of them. An HTTP request made with `http` has the same effect while it
waits for the server. PostgreSQL, MySQL and Redis do not, because their
connections wait without a thread. Until this changes, keep SQLite queries
short in a program that must answer quickly: use an index or read a large
table in pages. To stop a query that may take too long, use `tasks.withTimeout`. Another
task that should cancel it could be one of those that cannot wake up.

### One SQLite statement or a batch

Use `db.execute`, `db.query` or `db.runQuery` for a single statement.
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
A malformed frame returns `.invalid`.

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
| `SELECT`, `AUTH`, `HELLO` | `RedisOptions`, or `withConnection` |
| `RESET`, `QUIT`, `READONLY`, `READWRITE`, `ASKING`, `SCRIPT DEBUG`, and `CLIENT` with `SETNAME`, `SETINFO`, `TRACKING`, `CACHING`, `NO-EVICT`, `NO-TOUCH`, `CAPA` or `IMPORT-SOURCE` | `withConnection` |

After `withConnection` the pool keeps the connection only if it is as it
was before. It closes one with an open transaction, a watched key or a
changed setting. A transaction that the block left open is a mistake: its commands
are dropped, and the call returns `.err(.transaction(...))`.

`SUBSCRIBE` and its variants, `MONITOR`, `SYNC`, `PSYNC`, `REPLCONF` and
`CLIENT REPLY` do not answer with one reply. `RedisConn` and `RedisPool` refuse
them too. Open a stream with a `connections.WireDialer`, call `redis.redisHandshake` and
read each message with `redis.readValue(from:)`.

```finch
import redis

func rename(_ pool: redis.RedisPool, from old: String, to new: String) -> Result<[redis.RespValue], redis.RedisError> {
    pool.pipeline([["MULTI"], ["RENAME", old, new], ["SET", "renamed", new], ["EXEC"]])
}
```

A call waits up to 30 seconds for a connection and then returns `.err(.busy(...))`. The
text says what each connection is used for: the name of the command, or the text that you
pass as `withConnection(for: "...")`. `waitingAtMost(milliseconds:)` returns the pool with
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
