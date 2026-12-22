# RFC — One shared connection and one pool for every driver

**Status** — Proposed, not implemented. *Today* describes the library with the
driver fixes of December 2026. *Prototype* describes about 200 lines of plain
Finch that were run and measured, but are not in the library. No driver uses it.

## Summary

Add a module with two types that any network client can build on.

- **`Link`** lets many tasks share one connection. Each request gets its own
  reply. A reply that was not read to its end closes the connection.
- **`Pool`** lends connections of any kind, and takes back only clean ones.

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
| `.err(error)`, `?` or cancellation | The end of the reply was not reached | Closes |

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
several requests in a row without others in between uses `hold`:

```finch,ignore
notes.link.hold {
    let before = notes.get("a")?
    return notes.get("b")
}
```

## Reference-level explanation

### Turns

- `request` waits for its turn. The wait can be cancelled and leaves the
  connection alone.
- `hold` keeps the connection for a block and for the tasks that the block
  starts. Other tasks wait until it ends. A transaction is a `hold`.
- Each block has an identity that child tasks inherit through `tasks.Scoped`. It
  is compared with the block that holds the connection *now*. A task that outlives
  its block therefore waits like any other, and never joins the next transaction.
- A request from inside the block that is reading a reply gets `.busy` at once,
  because it could only wait for itself.

`sql.SqlSession` already follows these rules for transactions. It was tested on
PostgreSQL 15 and 19, MySQL 8.4, MariaDB 11.8 and SQLite, and would move here.

### The pool

`withConnection` waits for a permit, takes an idle connection or opens one, and runs
the block. Afterwards it asks the connection two things. A closed one is dropped. One
that is not *clean*, such as one with an open transaction, is closed, and a call
that seemed to succeed returns an error, because its work was rolled back.

`Connection.isClean()` reads what the server last reported. It costs no round trip.
`Connection.reset()` is optional and does nothing by default. A driver can use it to
clear session settings when its user asks for that. Repeated failures to open wait
longer each time, up to a limit.

`close` refuses new calls, closes idle connections at once and the others when they
come back.

### Many requests at the same time

What is sent and how the reply is read are separate, so `Link` can later send the
next request before the last reply has arrived. That would give Redis pipelining
without a change for callers. A driver has to opt in, because its reading block must
then not write. HTTP/2 mixes replies and needs a second implementation behind the
same `request`.

### What fits

| Client | Uses |
| --- | --- |
| PostgreSQL, MySQL, Redis | `Link` and `Pool` |
| SQLite | `Pool`, and the rules for `hold`. It has no stream. |
| SMTP | `Link`, with `hold` for one mail. Expected, not tried. |
| HTTP/1 with connection reuse | Both, if the Finch client gets it |
| libcurl, WebSocket and TLS senders | Neither. libcurl has its own pool, and messages of the others have no reply. |

### The contract kit

A driver gives the kit a few functions: connect, ask for a number and get it back,
make a slow request, leave a transaction open, and cut the connection. The kit then
checks sharing, cancellation at each step, a dead connection, an open transaction, a
full pool and shutdown. It can use a scripted server or a real one. For a scripted
server it also cuts one recorded reply at every byte, and adds stray bytes after it.

## What the prototype showed

- **Cancellation.** 64 tasks made 12,800 calls through a pool of 8, with deadlines of
  1 to 6 ms and a server that pauses inside replies. In six runs there were no wrong
  answers. Every permit came back, and no connection stayed open.
- **Speed.** Borrowing and returning a connection was not slower than today's pool.
  Both stop at about 100,000 borrows per second with 10 or 100 tasks. The lock around
  the idle list explains most of it. These numbers are from one run on a busy machine,
  before the locks in the runtime got faster. They have to be repeated.
- **One slot per connection in place of a list** was faster for 8 connections and half
  as fast for 100. It also seemed able to lose a connection when a task was cancelled.
  It is not proposed.

Not tested: TLS, a real server, and a driver that was moved over.

**One compiler gap is in the way.** `Pool<NoteServer>` cannot be shared between tasks,
because the compiler ignores the `Send` bound of an associated type. The prototype
writes `Pool<NoteServer, Notes>`. The cause is known and should be fixed first.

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

## Alternatives

1. **Only a pool.** The least code. Each driver would still have to keep replies
   apart, and that is where the bugs were.
2. **A framework for databases**, as in Elixir. It does more for SQL and nothing for
   mail or Redis.
3. **Forbid sharing a connection**, as Go does. A second task would get an error where
   it could simply wait. Finch prefers handles that several tasks can use.
4. **A task that owns each connection.** Good for many requests at once. It adds a
   handoff to every call, and lending rows to a block becomes harder. `Link` can
   change to this inside, without a change for callers.
5. **Put it into the Rust runtime.** The prototype needed nothing from there.

## Drawbacks

- New public names that drivers outside the library will depend on.
- `sql.WireStream`, its dialers and the TLS policy move, which breaks code that names
  them.
- A program can still block itself: two tasks that each hold one connection and want
  the other's, or a block that waits for a task that needs the same connection.
- A cancelled request cannot close a custom transport at once, because cleanup may not
  call unknown code. In a pool it goes away when the call ends. Held directly, it
  stays open until `close` or its last reference.

## Decisions

Recommendations are first. None of these is decided.

1. **A call on the pool inside its own transaction.**
   - *Refuse it*, with a message that says to use the connection passed to the block,
     or a second pool for work that must not be rolled back. A task that outlives
     the transaction is not affected.
   - *Run it inside the transaction.* Short to write, but an audit record that was
     meant to stay would be rolled back too.
   - *Run it outside*, as today. Go does this, and [its guide warns](https://go.dev/doc/database/execute-transactions)
     of inconsistent views and deadlocks. With a full pool it waits forever.
2. **The name of the module.** *`connections`*, as in `connections.Pool`. A local variable
   hides a module of the same name, and drivers call their variables `conn`, `link`
   and `wire` all the time. That speaks against these short names.
3. **The reply.** *Named cases*, `.answer` and `.refused`. A nested `Result` needs no new
   type, but `.ok(.ok(x))` and `.ok(.err(e))` are hard to read.

## Plan

1. Fix the `Send` bound of associated types in the compiler.
2. Add the module, the contract kit and the guide chapter "Writing a driver".
3. Move Redis first, because it has the most connection state. Then MySQL,
   PostgreSQL and SQLite, one commit each, with the real-server tests after each.
4. Delete the old pools. Repeat the measurements with 1, 10 and 100 tasks.
5. Build row streaming on top.
