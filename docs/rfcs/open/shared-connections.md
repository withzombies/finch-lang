# RFC — One shared connection and one pool for every driver

**Status** — Proposed, not implemented. *Today* describes the library with the
driver fixes of December 2026. *Prototype* describes about 200 lines of plain
Finch that were run and measured, but are not in the library. No driver uses it.
Revised on 22 December 2026 after a [study of the alternatives](#what-the-study-of-alternatives-found).
The parts marked *new* come from it and have not been built.

## Summary

Add a module with two types that any network client can build on.

- **`Link`** lets many tasks share one connection. Each request gets its own
  reply. A reply that was not read to its end closes the connection.
- **`Pool`** lends connections of any kind, and takes back only clean ones.
- *New:* the connection that a transaction block receives **carries the number of its
  block**. Child tasks can use it. After the block it returns an error.

The author of a driver writes the protocol: how to connect, what to send and when
a reply is complete. The rules about tasks, turns, cancellation and reuse are in
one place. A contract test kit checks each driver against them.

PostgreSQL, MySQL, SQLite and Redis move onto these types, and their own pool code
goes away. [Row streaming](streaming-queries.md) builds on them.

## Motivation

The first tests against real servers found the same few mistakes in several drivers:

| Mistake | Effect |
| --- | --- |
| Tasks shared a Redis connection without turns | 400 of 400 answers went to the wrong task |
| The same with PostgreSQL and MySQL | The program hung |
| A late reply stayed on the connection | The next command read it as its own |
| A pool took back a connection with an open transaction | The next caller's writes were rolled back |
| One task's statement ran inside another task's transaction | It was rolled back with it |

These are fixed. The study found more, and they are still there:

| Mistake | Effect |
| --- | --- |
| A connection is kept after its transaction | It can write into a later transaction of the same task, or of a child of that later block |
| `BEGIN` is sent as text on a shared connection | Other tasks' statements join the transaction |
| The pool is used inside its own transaction | With every connection taken this way, all the tasks wait forever |
| The server closed an idle connection | The next borrower gets the error |

None of these is about SQL or Redis. Each fix was written more than once, and a new
driver could repeat every mistake. An application that speaks SMTP has the same
problem and no library to help.

## Guide-level explanation

This is a driver for a server that answers `GET name` with `OK text` or `ERR why`.

```finch,ignore
pub class Notes { let link: Link<NoteError> }

impl Notes {
    pub func get(_ name: String) -> Result<String, NoteError> {
        self.link.request(f"GET {name}\n".utf8.toArray()) { stream in
            let reply = stream.readLine()?
            if reply.hasPrefix("OK ") { return .ok(.answer(reply.dropFirst(3))) }
            if reply.hasPrefix("ERR ") { return .ok(.refused(.server(reply.dropFirst(4)))) }
            return .err(.notAReply(reply))
        }
    }
}
```

The block says one of three things:

| Result | Meaning | The connection |
| --- | --- | --- |
| `.ok(.answer(value))` | The whole reply was read | Stays open |
| `.ok(.refused(error))` | The whole reply was read, and it is an error | Stays open |
| `.err(error)`, `?` or cancellation | The end of the reply was not reached | May close, and does today |

The mistake that is easy to make is the safe one. An early return closes the
connection and never leaves bytes for the next caller.

The rest of the driver says how to open, close and report errors:

```finch,ignore
impl LinkError for NoteError {
    static func refused(_ why: Refusal) -> NoteError { .refused(why) }
    static func failed(_ error: IOError) -> NoteError { .network(error) }
}
impl Connection for Notes {
    func isClosed() -> Bool { self.link.isClosed() }
    func close() { self.link.close(sending: "QUIT\n".utf8.toArray()) }
}
impl Endpoint for NoteServer {
    func open() -> Result<Notes, NoteError> {
        let stream = connections.Dialer.tcp().dial(self.address).mapError { e in NoteError.network(e) }?
        return .ok(Notes(link: Link.over(stream)))
    }
}
```

`Pool.of(NoteServer(address: "..."), limit: 8)` is then a pool. A caller who needs
several requests in a row without others in between uses `hold`. *New:* the block
receives the connection to use, and the driver passes it on:

```finch,ignore
impl Notes {
    pub func hold<T>(_ body: (Notes) -> T) -> T {
        self.link.hold { held in body(Notes(link: held)) }
    }
}

notes.hold { held in
    let before = held.get("a")?
    return held.get("b")
}
```

## Reference-level explanation

### Turns

- `request` waits for its turn. The wait can be cancelled and leaves the
  connection alone.
- `hold` keeps the connection for a block and for the tasks that the block
  starts. Other tasks wait until it ends. A transaction is a `hold`.
- *New:* the value that the block receives carries the number of the block. A request
  runs if the block that holds the connection *now* has that number, whichever task
  sends it. The check and the request are one turn. Otherwise the caller gets an error
  that names the ended block. A task that outlives its block fails instead of waiting,
  and never joins the next transaction.
- *New:* `tasks.Scoped` finds a call that goes around that value, from inside the block.
  It is used only to refuse such a call, as [decisions 1 and 2](#decisions) say.
- A request from inside the block that is reading a reply gets `.busy` at once,
  because it could only wait for itself.

`sql.SqlSession` has the turns and `hold` today, and would move here. It was tested on
PostgreSQL 15 and 19, MySQL 8.4, MariaDB 11.8 and SQLite. It asks which block the
*task* belongs to, not which block the connection came from. That is why a kept
connection can join a later transaction.

The value keeps the type of the pool or connection. A type of its own would also work,
but it adds nothing at run time and breaks every function that names the pool's type.

### The pool

`withConnection` waits for a permit, takes an idle connection or opens one, and runs
the block. Afterwards it asks the connection two things. A closed one is dropped. One
that is not *clean*, such as one with an open transaction, is closed, and a call
that seemed to succeed returns an error, because its work was rolled back.

`Connection.isClean()` reads what the server last reported. It costs no round trip.
`Connection.reset()` is optional and does nothing by default. A driver can use it to
clear session settings when its user asks for that. Repeated failures to open wait
longer each time, up to a limit.

*New:*

- The permit is fair and comes first. What is behind it, one list or a flag for each
  connection, waits for a measurement with the new mutexes.
- A connection goes back in the cleanup of `scoped`. A test that used ordinary code for
  this lost all 8 connections when its tasks were cancelled.
- Before it lends a connection, the pool looks whether the server closed it. Finch needs
  a way to look at a socket without waiting. A ping after a long idle time, a maximum
  age and a reset are options.
- Settings such as `SET` belong in a setup step when a connection opens.

`close` refuses new calls, closes idle connections at once and the others when they
come back.

### Many requests at the same time

What is sent and how the reply is read are separate, so `Link` can later send the
next request before the last reply has arrived. Callers would not change. This helps
when the network is slow. It does nothing when the server is busy, where only more
connections help. Redis comes first.

*New:* each driver also writes `skip`, which reads one whole reply and drops it. With
it, a cancelled request could leave the connection open later. That is not safe yet: a
cancelled read on the library's stream can lose bytes, and this has to be fixed first.
A driver's reading block must not write, and `hold` waits for all earlier replies.
HTTP/2 mixes replies and needs a second implementation behind the same `request`.

### What fits

| Client | Uses |
| --- | --- |
| PostgreSQL, MySQL, Redis | `Link` and `Pool` |
| SQLite | `Pool`, the rules for `hold`, and a turn for writers in the driver. It has no stream. |
| SMTP | `Link`, with `hold` for one mail. Expected, not tried. |
| HTTP/1 with connection reuse | Both, if the Finch client gets it |
| libcurl, WebSocket and TLS senders | Neither. libcurl has its own pool, and messages of the others have no reply. |

### The contract kit

A driver gives the kit a few functions: connect, ask for a number and get it back,
make a slow request, leave a transaction open, and cut the connection. The kit then
checks sharing, cancellation at each step, a dead connection, an open transaction, a
full pool and shutdown. It can use a scripted server or a real one. For a scripted
server it also cuts one recorded reply at every byte, and adds stray bytes after it.

*New:* it also checks a connection kept after its block, in the same task, a child and
another task. It checks a call that goes around the block, `BEGIN` as text and a dead idle
connection. It cancels thousands of loans and counts the connections that still work.

## What the prototype showed

- **Cancellation.** 64 tasks made 12,800 calls through a pool of 8, with deadlines of
  1 to 6 ms and a server that pauses inside replies. In six runs there were no wrong
  answers. Every permit came back, and no connection stayed open.
- **Speed.** Borrowing and returning a connection was not slower than today's pool.
  Both stop at about 100,000 borrows per second with 10 or 100 tasks. The lock around
  the idle list explains most of it. These numbers are from one run on a busy machine,
  before the locks in the runtime got faster. Do not use them until they are repeated.
- **One slot per connection in place of a list** was faster for 8 connections and half
  as fast for 100. It loses connections on cancellation only if they are not returned in
  the cleanup of `scoped`. It is open again.

Not tested: TLS, a real server, and a driver that was moved over.

**One compiler gap is in the way.** `Pool<NoteServer>` cannot be shared between tasks,
because the compiler ignores the `Send` bound of an associated type. The prototype
writes `Pool<NoteServer, Notes>`. The cause is known and should be fixed first.

## What the study of alternatives found

Four investigators worked apart and then tried to refute each other. They used the
compiler from before the new mutexes, no real server and no TLS. Three questions have
to be kept apart: may a connection **move** to another thread, may tasks **share** it,
and which requests belong to one **session**, such as a transaction. Finch already
solves the first two. The gaps are in sessions and in the pool.

| Idea | Verdict |
| --- | --- |
| A connection for each thread or worker | No. Many tasks run on one thread, so it still needs turns. A child on another thread misses its parent's transaction. |
| A thread or task id | No. A thread id can change during a wait, and children have other task ids. |
| A Finch `actor` for each connection | No. Its turns are the same. A child that joins the transaction stops the program, and the block cannot change the caller's variables. |
| A task that owns each connection | Later, inside `Link`, for many requests at once. |
| Turns and pool in Rust, or a Rust driver | No. The bugs were missing rules. The pool of sqlx also blocked when it was used inside its own transaction, until its time limit. |
| A language feature | Not needed for this. A *lent* type, which may not leave its block, would turn use after the block into a compile error. It deserves its own RFC. |

SQLite had a fault of its own. A writer waited for the lock of the file inside SQLite
and kept its thread, which the owner of the lock could need. Programs stood still for
up to 26 seconds. A separate change fixes it: writers of a pool wait in order
without a thread, and a pool transaction takes the write lock at its start.

## Prior art

| Library | What a driver writes | Who keeps replies apart |
| --- | --- | --- |
| Rust [bb8](https://docs.rs/bb8/latest/bb8/trait.ManageConnection.html) | `connect`, `is_valid`, `has_broken` | The driver |
| Rust [deadpool](https://docs.rs/deadpool/latest/deadpool/managed/trait.Manager.html) | `create`, `recycle` | The driver |
| Java [Commons Pool](https://commons.apache.org/proper/commons-pool/apidocs/org/apache/commons/pool2/PooledObjectFactory.html) | make, activate, validate, passivate, destroy | The driver |
| Go [database/sql](https://pkg.go.dev/database/sql/driver) | A few interfaces, with optional `ResetSession` and `IsValid` | Nobody shares: a `Conn` "is not used concurrently by multiple goroutines" |
| Elixir [DBConnection](https://db-connection.hexdocs.pm/DBConnection.html) | 14 callbacks | The library. A client that fails or times out during a request disconnects it |
| Rust [tokio-postgres](https://docs.rs/tokio-postgres/latest/tokio_postgres/) | A task owns the connection, and clients send it messages | That task |
| Rust [redis](https://docs.rs/redis/latest/redis/aio/struct.MultiplexedConnection.html) | One connection that can be cloned and carries many requests | The library. Blocking commands need their own connection |

This design takes from each:

- **Elixir**: a request that was cut short closes the connection. Its callbacks for
  prepare, begin and cursors are about databases, so they stay in `sql` here.
- **Go and bb8**: an optional reset, and a cheap check when a connection comes back.
- **tokio-postgres and redis**: many requests at once, as a later step.
- **sqlx**: a limit on the wait for a connection.

## Alternatives

1. **Only a pool.** The least code. Each driver would still have to keep replies
   apart, and that is where the bugs were.
2. **A framework for databases**, as in Elixir. It does more for SQL and nothing for
   mail or Redis.
3. **Forbid sharing a connection**, as Go does. A second task would get an error where
   it could simply wait. Finch prefers handles that several tasks can use.
4. **A task that owns each connection.** Good for many requests at once. It adds a
   handoff to every call, and lending rows to a block becomes harder. It saves
   connections more than time. `Link` can change to this inside, without a change for
   callers.
5. **Put it into the Rust runtime.** The prototype needed nothing from there, and
   Rust would need the same rules.

## Drawbacks

- New public names that drivers outside the library will depend on.
- `sql.WireStream`, its dialers and the TLS policy move, which breaks code that names
  them.
- A program can still block itself: two tasks that each hold one connection and want
  the other's, or a block that waits for a task that needs the same connection. The
  deadlock report does not see a wait for a pool, because it does not follow permits.
- On a connection that many tasks share directly, one time limit in the middle of a
  request closes it for all of them. A pool limits this to one caller.
- A connection used after its block is found when that line runs, not by the compiler.
- A cancelled request cannot close a custom transport at once, because cleanup may not
  call unknown code. In a pool it goes away when the call ends. Held directly, it
  stays open until `close` or its last reference.

## Decisions

Decisions 1 to 4 were taken on 22 December 2026, each for the option listed first.
Decisions 5 and 6 are open, with the recommendation first.

1. **A call on the pool inside its own transaction.**
   - *Refuse it*, with a message that says to use the connection passed to the block,
     or a second pool for work that must not be rolled back.
   - *Run it inside the transaction.* Short to write, but an audit record that was
     meant to stay would be rolled back too.
   - *Run it outside*, as today. Go does this, and [its guide warns](https://go.dev/doc/database/execute-transactions)
     of inconsistent views and deadlocks. With a full pool it waits forever.
2. **The same on a single connection**, where the block uses the outer variable.
   - *Refuse it too*, so that the rule is the same everywhere. This breaks code that
     works today, and the test `pgOtherTasksWaitForATransactionToEnd`.
   - *Run it inside the transaction*, as today. There is only one session, so the meaning
     is clear. One of the four investigators prefers this.
3. **A limit on the wait for a connection of the pool.**
   - *A default limit*, with an error that lists who holds the connections. A slow but
     healthy queue then fails too. The runtime needs a safe wait first, because
     `tasks.withTimeout { gate.acquire() }` can lose the permit.
   - *No limit*, as today. A caller can set a deadline.
4. **`BEGIN`, `MULTI` or `SELECT` as text on a shared connection.**
   - *Refuse it* outside a `hold`, and say to use `withTransaction`. This breaks programs
     that send `BEGIN` themselves.
   - *Allow it*, as today. Other tasks' statements can end up in the transaction.
5. **The name of the module.** *`connections`*, as in `connections.Pool`. A local variable
   hides a module of the same name, and drivers call their variables `conn`, `link`
   and `wire` all the time. That speaks against these short names.
6. **The reply.** *Named cases*, `.answer` and `.refused`. A nested `Result` needs no new
   type, but `.ok(.ok(x))` and `.ok(.err(e))` are hard to read.

## Plan

Faults to fix first, each on its own:

1. The `Send` bound of associated types in the compiler.
2. The bytes that a cancelled read on the library's stream loses.
3. A wait for a permit with a limit that cannot lose it, for decision 3.

Then:

4. Put the block's number into the connection in `SqlSession` and the three SQL pools, and
   apply decisions 1, 2 and 4. This needs none of the above.
5. Measure the pool with the new mutexes, with 1 task, one per core and 100. Choose the
   list or the flags.
6. Add the module, the contract kit and the guide chapter "Writing a driver".
7. Move Redis first, because it has the most connection state. Then MySQL,
   PostgreSQL and SQLite, one commit each, with the real-server tests after each.
8. Delete the old pools. Build row streaming on top.
