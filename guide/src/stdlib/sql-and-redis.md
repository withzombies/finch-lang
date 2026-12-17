# Composable SQL & Redis (`sql`, `sqlite`, `postgres`, `mysql`, `redis`)

```finch
import sql
import sqlite
import postgres
import mysql
import redis
```

Finch provides one **database-agnostic `SqlExecutor` trait** (`sql`) implemented identically by **`sqlite`** (native `libsqlite3`), **`postgres`** (pure-Finch PostgreSQL v3.0 wire protocol with SCRAM-SHA-256 & STARTTLS), **`mysql`** (pure-Finch MySQL v10 prepared binary protocol with `caching_sha2_password` & `CLIENT_SSL` STARTTLS), and **`MockSqlDb`**—alongside a pure-Finch RESP2/RESP3 **`redis`** client and `KvStore` trait. Every client supports concurrent green-thread connection pooling and pluggable transports (TCP, SOCKS5, HTTP `CONNECT`, and in-memory test hubs).

---

## Database-Agnostic SQL (`import sql`)

| API | Description |
| :--- | :--- |
| `SqlExecutor` | Core trait implemented by `SqliteDb`, `SqlitePool`, `PostgresConn`, `PostgresPool`, `MySqlConn`, `MySqlPool`, and `MockSqlDb`. |
| `SqlValue`, `ToSqlValue`, `SqlRow`, `QueryResult`, `ExecOutcome`, `SqlError` | Typed SQL values, named/indexed row getters (`row.int("id")`, `row.text("name")`), and normalized errors (`.constraint`, `.syntax`, `.transaction`, `.connection`). |
| `SqlDialect` & `rewritePlaceholders` | Quote- and comment-aware placeholder rewriting between `$1, $2` and `?` across PostgreSQL, MySQL, and SQLite. |
| `sql.exec`, `sql.queryAll`, `sql.queryOne`, `sql.queryOptional`, `sql.withTransaction` | Generic helpers that work unchanged on any `DB: sql.SqlExecutor` (automatically pinning a single pool connection across transactions). |
| `WireStream`, `WireDialer`, `WireTlsPolicy`, `SqlPool<C>` | Shared `Send` transport/proxy/STARTTLS/pooling substrate (`tcp`, `memory`, `socks5`, `httpConnect`, `withTlsUpgrade`). |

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

---

## SQLite, PostgreSQL & MySQL Drivers

| Module | Key Types | Highlights |
| :--- | :--- | :--- |
| `import sqlite` | `SqliteDb`, `SqlitePool` (`Send`) | Native `libsqlite3`, WAL mode, busy timeout, `execBatch`, nested `withSavepoint`, concurrent green-thread pool, plus top-level `sqlite.open(_:)`, `sqlite.inMemory()`, and `sqlite.openPool(_:maxConnections:)`. |
| `import postgres` | `PostgresConfig`, `PostgresConn`, `PostgresPool` (`Send`) | PostgreSQL v3.0 wire protocol, 8-byte `SSLRequest` STARTTLS, RFC 5802/7677 `SCRAM-SHA-256`, pipelined Extended Query, SQLSTATE classification, SOCKS5 & HTTP `CONNECT` proxy support. |
| `import mysql` | `MySqlConfig`, `MySqlConn`, `MySqlPool` (`Send`) | MySQL v10 binary protocol, `CLIENT_SSL` STARTTLS, `caching_sha2_password` & `mysql_native_password`, prepared binary statements (`COM_STMT_PREPARE`/`EXECUTE`/`CLOSE`), `$1` -> `?` rewriting, SOCKS5 & HTTP `CONNECT` proxy support. |

```finch
import sql
import sqlite

func openInMemoryAndSelect() -> Result<Int, sql.SqlError> {
    let db = sqlite.inMemory()?
    return sql.queryOne(db, "SELECT 42 AS answer", decodeRow: { row in
        row.int("answer")
    })
}
```

---

## Redis RESP2/RESP3 Client & Pool (`import redis`)

`redis` implements an iterative stack-safe RESP2 & RESP3 streaming parser/serializer, the 18-command **`KvStore`** trait (`ping`, `get`, `set`, `setEx`, `setNx`, `del`, `exists`, `incrBy`, `hset`, `hget`, `hgetall`, `lpush`, `rpush`, `lpop`, `rpop`, `lrange`, `sadd`, `smembers`), `InMemoryKvStore`, `RedisConn` (`AUTH`, `SELECT`, `HELLO 3`, single-roundtrip `pipeline`), and `Send` `RedisPool` over pluggable `RedisDialer` (`tcp`, `socks5`, `httpConnect`, `memory`).

```finch
import redis

func bumpCounter<K: redis.KvStore>(_ store: K, key: String) -> Result<Int, redis.RedisError> {
    return store.incrBy(key, by: 1)
}
```
