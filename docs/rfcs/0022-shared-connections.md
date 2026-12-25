# RFC 0022: Sharing database connections between tasks

**Status:** Accepted and implemented, with [row streaming](0023-streaming-queries.md).
All [decisions](#decisions) are taken. The guide describes the result in
[Writing a driver](../../guide/src/stdlib/writing-a-driver.md) and
[SQL and Redis](../../guide/src/stdlib/sql-and-redis.md). Small SQLite calls became
slower, as [the measurements](#before-and-after-the-move) show. The examples here do not compile on
their own.

## Summary

A database connection answers one request at a time. A Finch program has thousands of
tasks. This RFC says how the tasks share the connections, so that

- each task gets its own answer,
- the statements of a transaction stay together, and nobody else's get in,
- a mistake gives an error and not a program that hangs, and
- the author of a new driver does not have to solve any of this again.

It has two parts. The first makes transactions and pools safe in the drivers we have.
The second moves the shared rules into one module that every driver uses.

## Background

### A connection is one conversation

A program talks to PostgreSQL over a connection. It sends a query and reads the answer.
The answer has no label that says whose it is. It is simply the next thing to arrive:

```text
task A  →  SELECT name FROM users WHERE id = 1
task B  →  SELECT price FROM items WHERE id = 9
        ←  "Ada"
        ←  "12.50"
```

If both tasks read at once, B can receive "Ada". So tasks have to take turns: send,
read the whole answer, then let the next one go. MySQL and Redis work the same way.
SQLite has no network, but it too runs one statement at a time on each connection.

### The server remembers things about a connection

A transaction is a group of statements that all count or all do not. It belongs to
the connection:

```sql
BEGIN;
UPDATE items SET stock = stock - 1 WHERE id = 9;
INSERT INTO sales (item) VALUES (9);
COMMIT;
```

Whatever is sent on this connection between `BEGIN` and `COMMIT` is part of the
transaction, no matter which task sent it. If the transaction is undone, all of it is.
Turns alone are therefore not enough. For a transaction, one group of tasks needs the
connection to itself from beginning to end. Settings made with `SET` and temporary
tables belong to a connection in the same way.

### A pool provides the parallel work

One connection does one thing at a time, so a program opens several. A *pool* keeps
them and lends one to each task that asks. If all are lent, the next task waits. The
number has a limit because the server has one. PostgreSQL accepts 100 connections by
default.

### Three separate questions

Discussions about this mix up three things:

| Question | In Finch today |
| --- | --- |
| **Moving.** Can a connection be used from any OS thread? | Yes. No connection is tied to a thread. |
| **Sharing.** Can several tasks use one connection, and does each get its own answer? | Yes. They take turns. |
| **Sessions.** Do the statements of a transaction stay together, without others? | Mostly. This is where the problems are. |

## What goes wrong today

`sql.withTransaction` borrows a connection, sends `BEGIN`, runs a block and sends
`COMMIT`. It passes the connection to the block, here as `tx`:

```finch,ignore
sql.withTransaction(pool) { tx in
    _ = sql.exec(tx, "UPDATE items SET stock = stock - 1 WHERE id = 9")?
    return sql.exec(tx, "INSERT INTO sales (item) VALUES (9)")
}
```

Used like this, it works. Four mistakes are easy to make, and Finch does not report
any of them clearly.

**1. Using the pool inside the block.** Someone writes `pool` where `tx` was meant:

```finch,ignore
sql.withTransaction(pool) { tx in
    _ = sql.exec(tx, "UPDATE items SET stock = stock - 1 WHERE id = 9")?
    return sql.exec(pool, "INSERT INTO sales (item) VALUES (9)")   // not in the transaction
}
```

The pool lends a second connection, so the sale is stored even if the transaction is
undone. It gets worse under load. With a pool of 8 and 8 tasks in this block, every
connection is lent and every task waits for one more. They wait forever. With 4 tasks
it worked, so a test may not find it.

**2. Keeping `tx` after the block.** A program saves `tx` and uses it later. Meanwhile
the same task may have started another transaction on that connection. The late statement
then runs inside it. It reports success, and it disappears if that transaction is undone.

**3. Sending `BEGIN` as text.** After `sql.exec(db, "BEGIN")` on a connection that tasks
share, Finch does not know that a transaction is open. The statements of other tasks
join it.

**4. Borrowing a dead connection.** The server closes connections that were idle for
long. The pool does not notice, and the next borrower gets the error.

Behind these is a fifth problem. Each driver has its own pool code, and Redis has its
own turns as well. When tests against real servers found earlier mistakes, each had to be
fixed several times. A new driver could make them all again.

## Part 1: safe transactions and pools

This part changes the drivers we have. Programs that use `tx` inside the block do not
change.

### The connection knows its transaction

Every transaction gets a number. Finch does this already. New is that `tx` carries the
number. The real connection knows the number of the transaction that has it now. Before
each statement Finch compares the two:

```finch,ignore
var saved: sqlite.SqlitePool? = nil

sql.withTransaction(pool) { tx in          // transaction 7, and tx carries 7
    saved = .some(tx)
    return sql.exec(tx, "...")             // 7 has the connection: it runs
}

sql.withTransaction(pool) { tx in          // transaction 8
    guard let old = saved else { return .ok(()) }
    return sql.exec(old, "...")            // old carries 7, but 8 has it: an error
}
```

The error says that the transaction has ended. The number stays inside the program. The
server never sees it, so this works with every server.

**Child tasks can use `tx`.** It carries the same number wherever it goes, so their
statements belong to the transaction. A child that still runs after the block gets the
error at its next statement.

Finch now looks at the transaction that the *task* is in. In the example, the task really
is in transaction 8, which is why the old connection gets through today.

`tx` keeps the type of the pool or connection. Helper functions that take a
`SqlitePool` still accept it.

### Going around `tx` is an error

Inside the block, the pool and the original connection refuse to work:

```finch,ignore
sql.withTransaction(pool) { tx in
    sql.exec(pool, "...")   // error: use the connection that the block receives
}
```

This replaces the wait that never ends. It also applies when the block began on a single
connection `db` and uses `db` in place of `tx`. That works today, and the rule breaks
such code. In return, there is one rule for pools and connections. Work that must stay
even if the transaction is undone, such as an audit record, needs a second pool.

### `BEGIN` as text is refused on a shared connection

The error says to use `sql.withTransaction`. The driver does not guess from the text. It
reads the transaction state that the server reports, and for SQLite asks the library.
Someone who needs a special `BEGIN` first takes the connection for a block of their own.

### What the pool does

- **It waits for a limited time.** A task that finds every connection lent gets an error
  after a default limit. The error lists who has them. A caller can choose another limit.
- **It looks before it lends.** A connection that the server closed is replaced.
- **It takes back only clean connections.** One with an open transaction is closed, as
  today, and the call that left it open returns an error.
- **It never loses one.** A connection goes back even if its task is cancelled.
- **It is fair.** Tasks get connections in the order in which they asked.

Settings belong in a setup step that runs when a connection opens. A ping after a long
idle time, a maximum age and a reset between borrowers are options. They are off by
default because each costs a round trip or a new connection.

### Cancelled requests

A task can be cancelled after it sent a request and before it read the whole answer. The
rest of the answer would then reach the next task. The driver therefore closes the
connection. In a pool this affects only the task that was cancelled. On one connection
that many tasks share directly, all of them lose it. That is one more reason to use a
pool.

## Part 2: one implementation for every driver

The rules above are not about SQL. An SMTP or a Redis client needs most of them. A new
module, `connections`, has them once:

- **`Link`** is one connection with its turns and its blocks.
- **`Pool`** lends connections of any kind.

The author of a driver writes only the protocol. This is a client for an invented server
that answers `GET name` with `OK text` or `ERR why`:

```finch,ignore
pub class Notes { let link: Link<NoteError> }

impl Notes {
    pub func get(_ name: String) -> Result<String, NoteError> {
        self.link.request(f"GET {name}\n".utf8.toArray()) { stream in
            let reply = stream.readLine().mapError { e in NoteError.connection(.io(e)) }?
            if reply.hasPrefix("OK ") { return .ok(.answer(reply.dropFirst(3))) }
            if reply.hasPrefix("ERR ") { return .ok(.refused(.server(reply.dropFirst(4)))) }
            return .err(.notAReply(reply))
        }
    }

    pub func hold<T>(_ body: (Notes) -> Result<T, NoteError>) -> Result<T, NoteError> {
        self.link.hold { held in body(Notes(link: held)) }
    }
}
```

`request` waits for a turn, sends the bytes and lets the block read the reply. The
result of the block says whether the whole reply was read:

| Result | Meaning | The connection |
| --- | --- | --- |
| `.ok(.answer(value))` | The reply was read to its end | Stays open |
| `.ok(.refused(error))` | The reply was read to its end, and it is an error | Stays open |
| `.err(error)`, `?` or cancellation | Part of the reply may still arrive | Closes |

The easy mistake is the safe one: an early return closes the connection. So does a block
that forgets the end of the reply, if that has arrived already. A driver whose server also
sends messages that nobody asked for turns this off with `serverSendsNotices: true`.

`hold` is what a transaction uses. It gives the connection to one block, and `held` stops
working when that block ends. A transaction holds a second block inside the first and sends
`COMMIT` or `ROLLBACK` after it. A statement that still waited for its turn then gets an
error. Without this it ran after the transaction and stayed.

A driver also says how to open a connection, how to close it, whether it is clean and how to
make a connection for one loan. It can say how to read one whole reply and drop it, which is
for later, as described [below](#several-requests-at-once). `Pool.of(server, limit: 8)` is
then a complete pool, and a connection that a task keeps after its loan returns an error.

The options of the pool are methods that return the same pool: `waitingAtMost`,
`openingAtMost` and `replacingAfter`. `pingingAfterIdle` and `resettingBetweenLoans` exist
only if the driver has such a request. Otherwise the program does not compile.

The database servers share one more type, `sql.SqlPool`, which runs statements and
transactions on such a pool. `PostgresPool` and `MySqlPool` are names for it.

Redis knows from the name of a command what it does to the connection. `MULTI` and `WATCH`
are therefore refused outside a block before anything is sent. A pool gives each
`withConnection` block a connection of its own, as `hold` does.

| Client | Uses |
| --- | --- |
| PostgreSQL, MySQL, Redis | `Link` and `Pool` |
| SQLite | `Pool` and the rules for blocks. It has no stream. |
| SMTP, or HTTP/1 that keeps connections | Both. Expected, not tried. |
| `http` on libcurl, WebSocket | Neither. libcurl has its own pool, and WebSocket messages have no reply. |

### Tests that every driver can run

The module has a test kit. A driver tells it how to connect and make a request, and, if the
server can, how to ask for a number, make a slow request and leave a transaction open. The
report names what was not checked. The kit tries each mistake in this
document, cancels thousands of requests at every step, cuts a reply at every byte and
counts whether each connection came back. It works with a scripted server or a real one.

### Several requests at once

A client can send the next request before the last answer has arrived. If the network is
slow, one connection then does far more. If the server is busy, nothing improves, and
only more connections help. This fits Redis best.

`Link` keeps sending and reading apart, so this can come later without a change for
callers. It is not part of this proposal. Two things are missing: a cancelled request
must drop its own answer and not close the connection for all the others, and a cancelled
read on the library's stream can lose bytes today.

## Why not something else

Four investigators compared the alternatives, built small versions and tried to refute
each other.

**A connection for each thread.** Many tasks run on one thread and wait in the middle of
their queries, so they still need turns. A child task on another thread would use another
connection and miss its parent's transaction. Tasks will also be able to
[move between threads](0024-task-migration.md). The useful part of the idea, more connections
when there is more work, is what a pool does.

**A thread id or task id.** A thread id can change while a task waits. A task id differs
between a parent and its children, who share the transaction. The number of the
transaction is the id that fits.

**A connection as an actor.** An actor takes one call at a time, which gives the same
turns. A transaction is several calls with the caller's own code in between. As an actor
method, that block could not change the caller's variables, and a child task that joined
would stop the program as a deadlock.

**A task that owns the connection**, and receives requests as messages. The Rust driver
tokio-postgres does this. It is good for several requests at once and makes transactions
harder. `Link` can use it inside, later.

**Rust.** The mistakes were missing rules. Rust code needs the same rules. The pool of
the Rust library sqlx also waited for itself when it was used inside its own transaction,
until its time limit ended the wait. A wrapped Rust driver would also bring a second
scheduler and could not run a Finch block inside its transaction.

**A language feature.** The compiler could refuse to let `tx` leave its block, as it does
for a borrowed cursor. This would find a kept connection before the program runs. The
number finds it only when the line runs. [That proposal](0026-lent-values.md)
was turned down.

**Only a pool, and no `Link`.** Each driver would still keep replies apart by itself, and
that is where the first mistakes were.

### Other libraries

| Library | Who keeps replies apart | What we take |
| --- | --- | --- |
| Go [database/sql](https://pkg.go.dev/database/sql/driver) | Nobody. A driver's connection is not shared. | A check and an optional reset between borrowers |
| Rust [bb8](https://docs.rs/bb8/latest/bb8/trait.ManageConnection.html), [deadpool](https://docs.rs/deadpool/latest/deadpool/managed/trait.Manager.html) | The driver | A small interface for drivers |
| Java [Commons Pool](https://commons.apache.org/proper/commons-pool/apidocs/org/apache/commons/pool2/PooledObjectFactory.html) | The driver | |
| Elixir [DBConnection](https://db-connection.hexdocs.pm/DBConnection.html) | The library | A request that was cut short closes the connection |
| Rust [tokio-postgres](https://docs.rs/tokio-postgres/latest/tokio_postgres/), [redis](https://docs.rs/redis/latest/redis/aio/struct.MultiplexedConnection.html) | One task or the library | Several requests at once, later |
| Rust sqlx | The driver | A limit on the wait for a connection |

Go lets a program use the pool inside a transaction, and
[its guide warns](https://go.dev/doc/database/execute-transactions) of deadlocks and
inconsistent reads.

## What it costs

- Code that uses the pool or the original connection inside its block stops working, and
  so does code that sends `BEGIN` on a shared connection. finch-wisps has neither in its
  application and library code.
- A slow but healthy queue for a pool ends in an error at the time limit.
- A kept connection is found when the line runs, not by the compiler.
- Two tasks that each hold a connection and want the other's still block each other. In
  a pool, the time limit ends this.
- Drivers outside the library will depend on the new public names.
- `sql.WireStream`, its dialers and the TLS settings moved to the new module, which breaks
  code that names them.

## Decisions

Taken on 22 December 2026:

1. The pool is refused inside its own transaction.
2. The original connection is refused there too.
3. The wait for a pool connection has a default limit.
4. `BEGIN` and similar commands as text are refused on a shared connection.

Taken on 23 December 2026, when the work on this RFC was approved with its
recommendations:

5. **The name of the module.** *`connections`*. Short names such as `link` clash with the
   variables that drivers use.
6. **How a driver reports a reply.** *Named cases*, `.answer` and `.refused`. A nested
   `Result` needs no new type, but `.ok(.err(e))` is hard to read.
7. **The default time limit of decision 3.** *30 seconds*, adjustable for each pool. Other
   libraries use about the same.
8. **A timed wait for a permit.** *`gate.withPermit(waitingAtMost: ...) { ... }`*. Today
   `tasks.withTimeout { gate.acquire() }` can lose the permit for good, if the time runs out
   just as the task gets it. The limit covers the wait and not the work inside, and the
   permit always comes back. The pool needs this for decision 3. The limit is a number of
   milliseconds, as everywhere else, until there is a `Duration` type.

## Plan

**Part 1**, in this order:

1. *Done.* The number in `tx`, and decisions 1, 2 and 4. All the SQL drivers used one type
   for this, `sql.SqlSession`. Part 2 replaced it with `connections.Turns`.
2. *Done.* A wait for a permit with a time limit. Before, `tasks.withTimeout { gate.acquire() }` could
   lose the permit for good. Then decision 3. The new error is `.busy`, and it says what
   each connection is used for.
3. *Done.* `Socket.isQuiet()`, a way to look at a socket without waiting, and the check for dead connections.

**Part 2:**

4. *Done.* Fix a gap in the compiler: it ignored the `Send` requirement of an associated type, so
   tasks could not share a `Pool<NoteServer>`.
5. *Done.* Measure the pool with the new, faster mutexes. Choose between one list of free
   connections and a flag for each connection. It is a flag, for the reason
   [below](#one-list-or-a-flag-for-each-connection).
6. *Done.* Add the module, the test kit and a guide chapter, "Writing a driver".
7. *Done.* Move the drivers and delete the old pools.
8. *Done.* Build [row streaming](0023-streaming-queries.md) on top.

### One list or a flag for each connection

The first version kept the free connections in one list under a mutex. Tasks that wait for
a mutex gather on one thread and stay there. With such a pool, ten tasks did only as much as
one, even when each call worked for 150 µs outside the lock.

Now every connection has its own place, and a task claims one with an atomic step. One number
says which of 62 places are free, so a call does not visit the others. It takes the first free place that has a connection, so the same few do the work when little is going
on. A cancelled task gives its place back in the same way.

Calls per second on a Mac with 10 cores, which other programs were using too. One run each,
so only the large differences mean anything:

| The block | Limit | Tasks | One list | A flag each | Without a pool |
| --- | --- | --- | --- | --- | --- |
| Works for about 150 µs | 8 | 1 | 6,800 | 6,000 | 6,000 |
| | 8 | 10 | 7,000 | 19,000 | 23,000 |
| | 8 | 100 | 4,100 | 12,000 | 15,000 |
| | 100 | 100 | 3,900 | 21,000 | 18,000 |
| Waits for 1 ms | 8 | 10 | 5,700 | 5,900 | |
| | 100 | 100 | 33,000 | 31,000 | |
| Does nothing | 8 | 1 | 550,000 | 550,000 | |
| | 8 | 10 | 42,000 | 170,000 | |
| | 8 | 100 | 48,000 | 190,000 | |

What still limits a block that does nothing is counting the references to the shared pool.
That affects [every shared object](0027-shared-object-calls.md) and not only this one.

### Before and after the move

"Before" is part 1 with the old pools. Both versions ran in turns on a Mac with 10 cores, and
nothing else used it, except that a test suite was finishing during the SQLite rounds. All
values are calls per second, the median of three rounds, or five for SQLite. Every answer
was compared with the right one, and none was wrong.

Real servers in containers, with a pool of 8:

| Server | Request | 1 task | 10 tasks | 100 tasks |
| --- | --- | --- | --- | --- |
| PostgreSQL 19 | Query | 3,654 → 3,259 | 15,189 → 15,544 | 15,748 → 16,216 |
| | Transaction | 1,354 → 1,284 | 6,116 → 5,988 | 6,153 → 5,899 |
| MySQL 8.4 | Query | 2,061 → 2,047 | 8,571 → 8,620 | 8,645 → 8,583 |
| | Transaction | 1,034 → 977 | 4,683 → 4,545 | 4,694 → 4,484 |
| Redis 8.12 | `GET` | 3,534 → 3,331 | 18,966 → 18,639 | 18,975 → 18,604 |
| | 20 `GET` in a pipeline | 3,048 → 3,270 | 13,114 → 13,937 | 13,071 → 13,793 |

Redis with a pool of 100:

| Request | 1 task | 10 tasks | 100 tasks |
| --- | --- | --- | --- |
| `GET` | 3,664 → 3,445 | 21,598 → 21,436 | 32,258 → 32,867 |
| 20 `GET` in a pipeline | 937 → 1,677 | 10,781 → 12,820 | 14,981 → 22,471 |

SQLite, with a pool of 10:

| Work | 1 task | 10 tasks | 100 tasks |
| --- | --- | --- | --- |
| Read that computes for 0.1 ms | 9,624 → 9,293 | 15,384 → 44,843 | 14,430 → 44,642 |
| Small read | 106,382 → 83,449 | 70,175 → 56,127 | 65,789 → 73,081 |
| Transaction with a read and a write | 39,215 → 28,169 | 27,777 → 20,408 | 23,668 → 19,230 |

Reads that do real work now use the cores. A small SQLite read costs 2 to 4 µs more and a
transaction 10 to 13 µs, probably for the checks before and after each loan and block. With a
server behind a socket this is hardly visible.

The first version lost half of the `GET` calls with 100 connections and 100 tasks. Every call
looked at all the places from the first one on, and each look takes a reference to an object
that all cores share. Now a call reads from one number which of 62 places are free. Pipelines
were slow for the same reason: each of the 20 replies used the stream once. The driver now
takes all replies that have arrived in one step.

Transactions on a PostgreSQL server in memory vary between 2,500 and 8,500 per second in both
versions. The pipes in memory wait by looking again after a pause, so that measures the pause.

## What has been tested

A prototype of `Link` and `Pool`, about 200 lines of plain Finch, served 64 tasks with
12,800 calls through 8 connections, while deadlines cancelled many of them. There were no
wrong answers in six runs, and every connection came back. A separate small program
showed that a number in the connection refuses late use and still lets children work.

The module itself runs the test kit against scripted servers and against real ones:
PostgreSQL 15 and 19, MySQL 8.4, MariaDB 11.8, Redis 8.12 and Valkey 9.2.

Not measured on its own: the cost of comparing the number.

SQLite had one more problem, which a separate change fixes. A task that waited for the
write lock of the file blocked an OS thread, and the owner of the lock could need that
thread. Writers of a pool now wait in order, without a thread.
