# Writing a driver

[API reference](../api/connections.md) · [SQL and Redis](sql-and-redis.md)

A driver is a client for one kind of server: a database, a mail server, a
service of your own. The module `connections` has the parts that are the same
for all of them. It gives each task its own answer, keeps a transaction
together, and lends connections from a pool. You write the protocol.

This chapter builds a client for an invented server that stores notes. The client
sends `GET today`. The server answers `OK Buy seeds`, or `ERR` and a reason.

## Say what can go wrong

A driver has its own error type. It needs a place for the problems that
`connections` finds: a lost connection, a full pool, or a connection that is used in
the wrong place. Implement `ConnectionError` to say where they go.

```finch
import connections

enum NoteError: Equatable, Debug {
    /// The server read the request and said no.
    case server(String)
    case notAReply(String)
    case connection(connections.Problem)
}

impl connections.ConnectionError for NoteError {
    static func from(_ problem: connections.Problem) -> NoteError { .connection(problem) }
}
# func main() {
#     precondition(NoteError.from(.closed) == .connection(.closed))
# }
```

## Send a request and read its reply

A `Link` is one connection that tasks use in turns. `request` waits for the turn of
the task, sends the bytes and calls your block to read the reply:

```finch
import connections
# enum NoteError: Equatable, Debug {
#     case server(String)
#     case notAReply(String)
#     case connection(connections.Problem)
# }
# impl connections.ConnectionError for NoteError {
#     static func from(_ problem: connections.Problem) -> NoteError { .connection(problem) }
# }

struct Notes { let link: connections.Link<NoteError> }

impl Notes {
    func get(_ name: String) -> Result<String, NoteError> {
        self.link.request(f"GET {name}\n".utf8.toArray()) { stream in
            let line = stream.readLine().mapError { e in NoteError.connection(.io(e)) }?
            if line.hasPrefix("OK ") { return .ok(.answer(line.dropFirst(3))) }
            if line.hasPrefix("ERR ") { return .ok(.refused(.server(line.dropFirst(4)))) }
            return .err(.notAReply(line))
        }
    }
}

func main() {
    // Two ends of a connection in memory. The server's end has its replies ready.
    let (client, server) = connections.WireStream.memoryPair()
    let notes = Notes(link: connections.Link<NoteError>.over(client))

    precondition(server.writeText("OK Buy seeds\n").isOk)
    precondition(notes.get("today") == .ok("Buy seeds"))

    // The server said no. Its reply is complete, so the connection stays open.
    precondition(server.writeText("ERR no such note\n").isOk)
    precondition(notes.get("tomorrow") == .err(.server("no such note")))
    precondition(!notes.link.isClosed())

    // Nobody knows where this reply ends, so the connection closes.
    precondition(server.writeText("<html>\n").isOk)
    precondition(notes.get("today") == .err(.notAReply("<html>")))
    precondition(notes.link.isClosed())
}
```

The block says whether it has read the whole reply:

| Result | Meaning | The connection |
| --- | --- | --- |
| `.ok(.answer(value))` | The reply was read to its end | Stays open |
| `.ok(.refused(error))` | The reply was read to its end, and it is an error | Stays open |
| `.err(error)`, `?` or cancellation | Part of the reply may still arrive | Closes |

If in doubt, return `.err`. A closed connection costs a new one. A connection with
the rest of a reply in it gives the next task a wrong answer.

The link also closes the connection if more than the reply has arrived when the block
returns. Some servers send messages that nobody asked for, as PostgreSQL does. Create
the link with `serverSendsNotices: true` for those, and skip the messages in your
block. The link then cannot find a reply that you did not read to its end.

**Reject** a block that returns the value alone. It does not say that the reply is
complete. Finch reports `E0371` at `line`, because it expects a `Reply`.

```finch,compile_fail
import connections

enum NoteError: Equatable, Debug { case connection(connections.Problem) }
impl connections.ConnectionError for NoteError {
    static func from(_ problem: connections.Problem) -> NoteError { .connection(problem) }
}

func get(_ link: connections.Link<NoteError>) -> Result<String, NoteError> {
    link.request("GET today\n".utf8.toArray()) { stream in
        let line = stream.readLine().mapError { e in NoteError.connection(.io(e)) }?
        return .ok(line)
    }
}
```

The stream belongs to this one request. The block can only read from it, and a stream
that you keep returns an error afterwards. Use `withTurn` if you must send again after
you have read something, or if the message depends on the state of the connection.

## Keep a transaction together

`hold` gives the connection to one block. Other tasks wait until it ends. The link
that the block receives also works in child tasks, and returns an error once the block
is over. The outer link returns an error inside the block. The same holds for a smaller
block that you make with the link of a block.

If your server can keep something open between two requests, tell the link how to end
it. The `undo` block runs before anybody else gets the connection. It ends what is open
and returns its name, or returns `nil`. Here the server collects changes after `BEGIN`:

```finch
import connections
# enum NoteError: Equatable, Debug {
#     case server(String)
#     case connection(connections.Problem)
# }
# impl connections.ConnectionError for NoteError {
#     static func from(_ problem: connections.Problem) -> NoteError { .connection(problem) }
# }

// Whether the server collects changes now. All links of the connection share it.
class Draft { let isOpen: Mutex<Bool> = Mutex(false) }

struct Notes {
    let link: connections.Link<NoteError>
    let draft: Draft
}

func exchange(_ stream: connections.WireStream, _ text: String) -> Result<connections.Reply<String, NoteError>, NoteError> {
    stream.writeText(text + "\n").mapError { e in NoteError.connection(.io(e)) }?
    let line = stream.readLine().mapError { e in NoteError.connection(.io(e)) }?
    return .ok(if line.hasPrefix("ERR ") { .refused(.server(line)) } else { .answer(line) })
}

impl Notes {
    static func over(_ stream: connections.WireStream) -> Notes {
        let draft = Draft()
        let link = connections.Link<NoteError>.over(stream) { stream in
            if !draft.isOpen.read() { return .ok(nil) }
            guard case .answer(_) = exchange(stream, "UNDO")? else { return .err(.server("UNDO failed")) }
            _ = draft.isOpen.update { _ in false }
            return .ok(.some("a draft"))
        }
        return Notes(link: link, draft: draft)
    }

    func send(_ text: String) -> Result<String, NoteError> {
        self.link.withTurn { stream in
            let reply = exchange(stream, text)?
            if case .answer(_) = reply {
                if text == "BEGIN" { _ = self.draft.isOpen.update { _ in true } }
                if text == "COMMIT" { _ = self.draft.isOpen.update { _ in false } }
            }
            return .ok(reply)
        }
    }

    func transaction<T>(_ body: (Notes) -> Result<T, NoteError>) -> Result<T, NoteError> {
        self.link.hold { outer in
            let around = self.copy(link: outer)
            _ = around.send("BEGIN")?
            // The smaller block ends before COMMIT, so nothing can follow it.
            let value = outer.hold { inner in body(self.copy(link: inner)) }?
            _ = around.send("COMMIT")?
            return .ok(value)
        }
    }
}

func main() {
    let (client, server) = connections.WireStream.memoryPair()
    let notes = Notes.over(client)
    withScope { scope in
        scope.spawn { while server.readLine().isOk { _ = server.writeText("OK\n") } }

        let changed = notes.transaction { held in
            // The connection around the block is refused here.
            precondition(notes.send("SET today Rest").isErr)
            return held.send("SET today Sow")
        }
        precondition(changed == .ok("OK"))

        // An error leaves the block early. The link sends UNDO.
        let failed: Result<String, NoteError> = notes.transaction { _ in .err(.server("changed my mind")) }
        precondition(failed == .err(.server("changed my mind")))
        precondition(!notes.draft.isOpen.read())

        // Without a block, other tasks could join the draft.
        precondition(notes.send("BEGIN") == .err(.connection(.leftOpen("a draft"))))
        notes.link.close()
    }
}
```

If a block is cancelled, the link closes the connection, because nothing may wait for the
server then.

Base the decision on what the server reports, if it does. PostgreSQL, MySQL and SQLite
tell the driver after every statement whether a transaction is open. The texts of the
requests are only a guess, since a stored procedure can begin one too. The server here
has no such report.

## Lend connections from a pool

A pool needs to know how to open a connection, close it, look at it and make one for a
loan. That is the trait `Driver`:

```finch
import connections
import time
# enum NoteError: Equatable, Debug {
#     case server(String)
#     case connection(connections.Problem)
# }
# impl connections.ConnectionError for NoteError {
#     static func from(_ problem: connections.Problem) -> NoteError { .connection(problem) }
# }
# struct Notes { let link: connections.Link<NoteError> }
# impl Notes {
#     func get(_ name: String) -> Result<String, NoteError> {
#         self.link.request(f"GET {name}\n".utf8.toArray()) { stream in
#             .ok(.answer(stream.readLine().mapError { e in NoteError.connection(.io(e)) }?))
#         }
#     }
# }

struct NoteServer {
    let address: String
    let dialer: connections.WireDialer
}

impl connections.Driver for NoteServer {
    func open() -> Result<Notes, NoteError> {
        let stream = self.dialer.dial(self.address).mapError { e in NoteError.connection(.io(e)) }?
        return .ok(Notes(link: connections.Link<NoteError>.over(stream)))
    }

    func close(_ connection: Notes) { connection.link.close() }

    func readiness(_ connection: Notes) -> connections.Readiness { connection.link.readiness() }

    func lend<T>(_ connection: Notes, _ body: (Notes) -> Result<T, NoteError>) -> Result<T, NoteError> {
        connection.link.lend { link in body(Notes(link: link)) }
    }
}

impl connections.PingingDriver for NoteServer {
    func ping(_ connection: Notes) -> Result<Void, NoteError> { connection.get("ping").map { _ in () } }
}

func main() {
    let network = connections.MemoryNetwork.create()
    network.listen("notes").use { listener in
        let server = NoteServer(address: "notes", dialer: connections.WireDialer.memory(network))
        let pool = connections.Pool.of(server, limit: 8)
            .waitingAtMost(time.Duration.seconds(5))
            .pingingAfterIdle(time.Duration.minutes(1))
        withScope { scope in
            scope.spawn {
                guard case let .ok(client) = listener.accept() else { return }
                while client.readLine().isOk { _ = client.writeText("Buy seeds\n") }
            }
            var kept: Notes? = nil
            let note = pool.withConnection(for: "the note of today") { notes in
                kept = .some(notes)
                return notes.get("today")
            }
            precondition(note == .ok("Buy seeds"))
            // The loan is over, and with it the connection that the block kept.
            guard let old = kept else { return }
            precondition(old.get("today").isErr)
            pool.close()
        }
    }
}
```

- `open` does everything that a borrower expects: connect, log in, and make the
  settings that every borrower needs. If it fails after the connection is open, close
  that. The pool cancels it after the time of `openingAtMost`.
- `readiness` must not wait for the server. `Link.readiness` is enough for a server that
  keeps nothing open. Otherwise look at your own state first, and return
  `.leftOpen("a transaction")`. The pool then closes the connection, and the call that
  left it open returns an error.
- `lend` makes a connection that stops working when the loan ends. Without it, a task
  that keeps its connection can use it at the same time as the next borrower.
- `close` can run twice for one connection.

The pool does the rest. It opens connections when they are needed, lends them in the
order in which tasks ask, limits the wait, and replaces the ones that the server closed.
A program sees the same behavior as with [the pools for SQL](sql-and-redis.md#when-every-connection-is-in-use).

**Reject** an option that the driver cannot offer. `pingingAfterIdle` needs a
`PingingDriver`, and `resettingBetweenLoans` a `ResettingDriver`. Finch reports `E0368`
at the call.

```finch,compile_fail
import connections
import time

enum OfficeError: Equatable, Debug { case problem(connections.Problem) }
impl connections.ConnectionError for OfficeError {
    static func from(_ problem: connections.Problem) -> OfficeError { .problem(problem) }
}

struct Office {}
impl connections.Driver for Office {
    func open() -> Result<Int, OfficeError> { .ok(42) }
    func close(_ connection: Int) {}
    func readiness(_ connection: Int) -> connections.Readiness { .ready }
}

func patient() -> connections.Pool<Office> {
    connections.Pool.of(Office(), limit: 2).pingingAfterIdle(time.Duration.minutes(1))
}
```

**Reject** a connection that tasks cannot share. The pool hands a connection from one
task to the next, on any thread. Keep what changes in an `Atomic` or a `Mutex`. Finch
reports `E0267` at the `impl` and names the type, here `Counter`.

```finch,compile_fail
import connections

enum CountError: Equatable, Debug { case problem(connections.Problem) }
impl connections.ConnectionError for CountError {
    static func from(_ problem: connections.Problem) -> CountError { .problem(problem) }
}

class Counter { var requests: Int = 0 }

struct Counters {}
impl connections.Driver for Counters {
    func open() -> Result<Counter, CountError> { .ok(Counter()) }
    func close(_ connection: Counter) {}
    func readiness(_ connection: Counter) -> connections.Readiness { .ready }
}
```

## Reach the server through TLS or a proxy

Take a `WireDialer` in your settings and call `dial`. The program then decides how the
connection is made. `WireDialer.tcp()` is a direct one, `memory` is for tests, and
`socks5` and `httpConnect` go through a proxy.

Take a `WireTlsPolicy` too, and keep it apart from the dialer, so that another dialer never takes
the TLS away. If the server expects TLS from the first byte, as Redis does, call `policy.apply`
as soon as the stream is open, unless the mode is `.disable`. If it switches to TLS after a
request, as PostgreSQL and MySQL do, send the request on the plain stream first. Give the
link the stream that `policy.apply` returns.

If the protocol can tie a login to the certificate of the server, as SCRAM-SHA-256-PLUS does, ask the
stream for `serverEndPointBinding()`. It is `nil` without TLS, and an error for a certificate that has
[no such value](tls-and-http.md#tie-a-login-to-the-connection). Do not go on without a binding in that case
if the server offers one.

## Let the kit try your driver

`checkDriver` tries the mistakes that programs and networks make. It keeps connections
after their loan, cancels thousands of requests at every step, cuts replies after every
byte, and checks that each connection came back. Implement `TestedDriver` in a test and
tell it how to make a request that works and one that the server refuses:

```finch
import connections
# enum NoteError: Equatable, Debug {
#     case server(String)
#     case connection(connections.Problem)
# }
# impl connections.ConnectionError for NoteError {
#     static func from(_ problem: connections.Problem) -> NoteError { .connection(problem) }
# }
# struct Notes { let link: connections.Link<NoteError> }
# impl Notes {
#     func send(_ text: String) -> Result<String, NoteError> {
#         self.link.request((text + "\n").utf8.toArray()) { stream in
#             let line = stream.readLine().mapError { e in NoteError.connection(.io(e)) }?
#             return .ok(if line.hasPrefix("ERR ") { .refused(.server(line)) } else { .answer(line) })
#         }
#     }
# }
# struct NoteServer { let dialer: connections.WireDialer }
# impl connections.Driver for NoteServer {
#     func open() -> Result<Notes, NoteError> {
#         let stream = self.dialer.dial("notes").mapError { e in NoteError.connection(.io(e)) }?
#         return .ok(Notes(link: connections.Link<NoteError>.over(stream)))
#     }
#     func close(_ connection: Notes) { connection.link.close() }
#     func readiness(_ connection: Notes) -> connections.Readiness { connection.link.readiness() }
#     func lend<T>(_ connection: Notes, _ body: (Notes) -> Result<T, NoteError>) -> Result<T, NoteError> {
#         connection.link.lend { link in body(Notes(link: link)) }
#     }
# }

impl connections.TestedDriver for NoteServer {
    func accepted(_ connection: Notes) -> Result<Void, NoteError> { connection.send("GET today").map { _ in () } }
    func refused(_ connection: Notes) -> Result<Void, NoteError> { connection.send("WHAT").map { _ in () } }
    func dialing(_ change: (connections.WireDialer) -> connections.WireDialer) -> NoteServer? {
        .some(NoteServer(dialer: change(self.dialer)))
    }
}
# func serve(_ stream: connections.WireStream) {
#     while case let .ok(line) = stream.readLine() {
#         _ = stream.writeText(if line.hasPrefix("GET ") { "OK Buy seeds\n" } else { "ERR no such request\n" })
#     }
#     stream.close()
# }
# func serveAll(_ listener: connections.MemoryListener) {
#     withScope { clients in
#         while case let .ok(client) = listener.accept() { clients.spawn { serve(client) } }
#     }
# }

@Test
func notesPassTheKit() {
    let network = connections.MemoryNetwork.create()
    let listener = network.listen("notes")
    withScope { scope in
        scope.spawn { serveAll(listener) }
        let report = connections.checkDriver(NoteServer(dialer: connections.WireDialer.memory(network)), cancelled: 300)
        #expect(report.failures == [])
        // This server cannot return a number, so nothing showed that answers are not mixed up.
        #expect(report.skipped.contains("own answers"))
        listener.close()
    }
}
```

`report.skipped` names what the kit could not check. Each name goes away with one more
function: `number` asks for a value that only this request gets back, `slowNumber` takes a
few milliseconds, `block` runs a transaction, `leaveOpen` forgets one, and `hangUp` makes
the server close the connection. Write at least `number`, because only that shows that
each task gets its own answer.

Run the kit against a real server as well. A scripted one makes the mistakes that you
thought of.

## Drivers without a stream

SQLite has no network, but one connection still runs one statement at a time. Such a
driver uses `Turns` directly. `Link` has the same rules, with a stream.

```finch
import connections

enum StoreError: Equatable, Debug { case problem(connections.Problem) }
impl connections.ConnectionError for StoreError {
    static func from(_ problem: connections.Problem) -> StoreError { .problem(problem) }
}

func main() {
    let turns = connections.Turns<StoreError>.create { .ok(nil) }
    let total: Result<Int, StoreError> = turns.hold { held in
        let first = held.run { .ok(40) }?
        let second = held.run { .ok(2) }?
        // Outside work waits, and a call on the outer turns is refused.
        precondition(turns.run { .ok(0) }.isErr)
        return .ok(first + second)
    }
    precondition(total == .ok(42))
}
```

## Read a URL

If people get the address of your server as a URL, read it with `connections.ServerUrl.parse`. Say which
schemes and parameters you know, and everything else becomes an error. The errors never quote the URL, so
the password stays out of logs. `url.tls` turns a parameter such as `sslmode` into a `WireTlsPolicy`.

```finch
import connections

struct NotesConfig { let host: String; let port: Int; let password: String }

// This is no `FromText`, because `cli` shows a text that it cannot read.
func readNotesUrl(_ text: String) -> Result<NotesConfig, String> {
    let url = connections.ServerUrl.parse(text, schemes: ["notes"], port: 7070, parameters: [])?
    return .ok(NotesConfig(host: url.host, port: url.port, password: url.password ?? ""))
}

func main() {
    precondition(readNotesUrl("notes://:a%2Fb@db.example.com").map { c in c.password } == .ok("a/b"))
    precondition(readNotesUrl("notes://:pw@db.example.com?color=blue").err() == .some("it has unknown parameters: \"color\". None are known"))
}
```

## Drivers for SQL

If your server speaks SQL, implement `sql.SqlReader` and `sql.SqlExecutor` for the connection,
with `hold` in its `pinned`, and `sql.SqlDriver` for the server. `sql.SqlPool` is then the whole pool. It
runs statements and `sql.withTransaction`. `sql.ReadOnlyServer` makes a pool that only reads from
the same driver. The PostgreSQL driver names its pools like this:

```finch,ignore
pub typealias PostgresPool = sql.SqlPool<PostgresServer>
pub typealias PostgresReadPool = sql.SqlPool<sql.ReadOnlyServer<PostgresServer>>
```

`SqlDriver.create` receives `readOnly: true` for the second one. Ask the server in `open` to
refuse every change of this session, and return its error if it says no. Return
`sql.onlyReads()` when the server then refuses a write.

A program must be able to tell [whether a write is stored](sql-and-redis.md#is-the-write-stored). These rules
are for `execute`, `executeReturning` and `executeEach` outside a block of `sql.withTransaction`, and for the
`commitTransaction` that ends the outermost block:

- If the server has the whole request and its answer is lost, return
  `sql.mayBeStored(after: error)`. It changes only an error that ends the connection.
- If the server says that the statement succeeded and that no transaction is open, but you cannot read one of its
  rows, return `.stored(why)`.
- If the request could not be sent, or the server refused it, return the error as it is.

`sql.withTransaction` keeps the case of the error from `commitTransaction`. So `.connection` from there says that
nothing is stored.

[stdlib/postgres/pool.finch](https://github.com/withzombies/finch-lang/blob/main/stdlib/postgres/pool.finch)
is the rest of that file. Use `sql.SqlError` as the error type.

People write `?` or `$1`, and your server reads one of them. `sql.StatementCache` translates
a text once and remembers the result. Give each connection one cache. If your server has
prepared statements, keep each one under the place that `find` returns, and compare its text:

```finch
import sql

func main() -> Result<Void, sql.SqlError> {
    let statements = sql.StatementCache.create(atMost: 32)
    let (statement, place) = statements.find("SELECT name FROM birds WHERE id = ?", for: .postgres)?
    precondition(statement.text == "SELECT name FROM birds WHERE id = $1" && place == 0)
    precondition(statement.bind([.int(7)]) == .ok([.int(7)]))
    return .ok(())
}
```

`sql.execBatch` calls `executeEach`, which runs `execute` for each list of values. Write your
own `executeEach` if the server can take many lists at once.

`insertRows` has a default too, which sends `INSERT` in a transaction. If your server has a faster way
to load a table, implement it. `sql.InsertTarget` quotes the names and finds a row with the wrong
number of values:

```finch
import sql

func main() -> Result<Void, sql.SqlError> {
    let target = sql.InsertTarget.of("birds", schema: "", columns: ["name", "weight"])?
    precondition(target.text(for: .postgres) == "\"birds\" (\"name\", \"weight\")")
    precondition(target.problem(with: [.text("wren"), .int(9)], row: 1).isNone)
    return .ok(())
}
```

Keep these promises, which [stdlib/postgres/copy.finch](https://github.com/withzombies/finch-lang/blob/main/stdlib/postgres/copy.finch)
shows:

- **All or none.** Only the end of the items makes the server store anything. An error of the block, a
  cancellation and a lost connection never look like that end.
- **Read while you send.** A server can write a warning for each row. If nobody reads them, both
  sides wait for ever.
- **Take the next item only when the server has room**, and stop soon after it refuses a row.
- **Refuse a call from the block** by passing `sql.stillStoring()` to `Link.withTurn`.

A type that wraps another executor must pass `insertRows` on to it. The default would work, but
PostgreSQL would then get `INSERT`.

### Rows in parts

`withRows` reads one reply in parts. Everything about tasks, turns, blocks and errors is in
`sql`, so your driver writes only these parts:

| Part | What it does |
| --- | --- |
| **Ask** | Sends the statement and reads up to the names of the columns. Returns `.refused` if the server says no. |
| `next()` | Returns a block of whole rows that have arrived, at most 64 KiB or one larger row, or `nil` after the last byte of the reply. |
| **Decode** | Turns a block into rows. It runs on any task and never touches the connection. |
| `finish()` | Runs once at the end, on every exit except cancellation. `sql.skipRows` reads what is left. |

`next` and `finish` are the methods of `sql.RowReply`. Pass the reply to `sql.readRows`:

```finch
import connections
import sql
import strings

// This server answers with one number on each line, and an empty line at the end.
class Numbers {
    let stream: connections.WireStream
    // 1 after the empty line. Later calls must not wait for another one.
    let isOver: Atomic<Int> = Atomic(0)
}

impl sql.RowReply for Numbers {
    func next() -> Result<sql.RowBlock?, sql.SqlError> {
        if self.isOver.read() > 0 { return .ok(nil) }
        let line = self.stream.readLine().mapError { e in sql.sqlErrorFromIO(e) }?
        if line.isEmpty {
            _ = self.isOver.add(1)
            return .ok(nil)
        }
        return .ok(.some(sql.RowBlock.of(size: line.utf8.count) {
            match Int.parse(line) {
                case let .ok(n) => sql.DecodedRows.of(columns: ["n"], values: [[.int(n)]], problem: nil)
                case .err(_) => sql.DecodedRows.of(columns: ["n"], values: [], problem: .some(.decode(f"no number: {line}")))
            }
        }))
    }
    func finish() -> Result<Void, sql.SqlError> { sql.skipRows(self, for: .kept).map { _ in () } }
}

func numbers<T, E>(
    _ link: connections.Link<sql.SqlError>, mapError: ((sql.SqlError) -> E) & Send,
    _ body: (sql.SqlRows<sql.SqlRow, E>) -> Result<T, E>
) -> Result<T, E> {
    sql.readRows(over: link, for: .kept, mapError: mapError, ask: { stream -> Result<connections.Reply<Numbers, sql.SqlError>, sql.SqlError> in
        stream.writeText("NUMBERS\n").mapError { e in sql.sqlErrorFromIO(e) }?
        return .ok(.answer(Numbers(stream: stream)))
    }, body)
}

func main() {
    let (client, server) = connections.WireStream.memoryPair()
    let link = connections.Link<sql.SqlError>.over(client)
    precondition(server.writeText("20\n22\n\n").isOk)
    let sum = numbers(link, mapError: { e in e }) { rows in
        var sum = 0
        for row in rows { sum += (row?).int("n")? }
        return .ok(sum)
    }
    precondition(sum == .ok(42))
}
```

Any task may call `next`, one at a time, and it can be cancelled while it waits. The next
call must then find the same message again. So take a message only when it has arrived whole,
with `stream.waitForMore(until:)` and `stream.consume`, and send nothing in `next`.
`finish` runs in the task of the block, and may send.

`sql.RowSession` says how long the connection lives. It is `.kept` for `SqlReader.withRows`
on a connection. A pool calls `SqlDriver.withRows(on:)`, which passes `.once`. Run the statement
there in a transaction that only reads, and return `sql.onlyReads()` if the server
refuses a write. `skipRows` then stops after 1 MiB. If it returns `false`, close the connection.

A database can end a transaction by itself. If later statements were sent anyway, it would
store each one at once. So give the connection of a block inside a transaction a mark, check
before each statement whether the database still has the transaction open, and otherwise send
nothing. Implement `commitTransaction` with the same check. `sql.TransactionWatch` remembers
the last statement and writes the error.

`transactionDepth` is that mark as a number, and has no default. It is 0 outside a transaction.
In `pinned`, ask whether a transaction is open. If so, the connection of the block is one deeper than
yours. `sql.beginStatement(at:for:)` and `sql.commitStatement(at:)` give the text for each depth,
which is `BEGIN` and `COMMIT` at 0 and a savepoint below.

An executor that wraps another one, to count or time its statements for example, forwards
`transactionDepth`, `beginTransaction` and `commitTransaction`. None of them has a default. With a wrong
depth it would send `BEGIN` inside a transaction, and without the commit of the driver it would
report success for work that the database has thrown away.

An executor must implement `withRows` and `pinned` with `mapError:`. The short forms forward to
them. Neither has a default, because reading everything first or changing the connection in a
transaction would surprise the caller. In `pinned`, `sql.blockResult` carries an error of the block's own type past `Link.hold`.
