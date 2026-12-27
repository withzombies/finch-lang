# RFC 0048: Listening to PostgreSQL and Redis

**Status:** Accepted by Ryan on 27 December 2026, with every recommendation, and implemented. See [Listening for messages](../../guide/src/stdlib/listening.md). *Today* describes the compiler at `e1714612` (December 2026). Examples marked `ignore` show the proposal. The guide has them as programs that CI compiles.

## Summary

PostgreSQL and Redis can both tell a program that something happened. PostgreSQL calls this `NOTIFY`, Redis calls it `PUBLISH`. Finch can send such messages today, but it cannot receive them. I propose one call for both:

```finch,ignore
db.withMessages(from: "sightings") { events in
    for event in events {
        match event? {
            case .refresh(_) => reloadEverything()     // first of all, and after every gap
            case let .message(text) => show(text)
        }
    }
    return .ok(())
}
```

All subscribers of a pool share **one** extra connection. A slow loop never holds up the others. Both servers forget messages that nobody hears, so **the type says when some may be missing**: `.refresh` comes first and after each gap, always once the program is listening again. A prototype did this against real servers. I recommend building it in five steps.

## Motivation

This program runs today, and loses its message without a word:

```finch
import postgres
import process
import sql
import tasks
import time

func main() -> Result<Void, sql.SqlError> {
    let port = Int.parse(process.envVar("PG") ?? "").unwrapOr(5432)
    let config = postgres.PostgresConfig.connect(
        host: "127.0.0.1", port: port, user: "postgres", password: "", database: "postgres")
    let listener = postgres.PostgresConn.connect(config)?
    let other = postgres.PostgresConn.connect(config)?

    print(f"LISTEN: {listener.execute("LISTEN sightings")!r}")
    other.execute("NOTIFY sightings, 'a wren'")?
    tasks.sleep(time.Duration.milliseconds(200))
    // The message has arrived by now. There is no call that returns it.
    print(f"next reply: {listener.query("SELECT 1 AS one", params: [])!r}")
    listener.close()
    other.close()
    return .ok(())
}
```

At `e1714612` with PostgreSQL 19.0 it prints:

```text
LISTEN: ok(ExecOutcome(rowsAffected: 0, lastInsertId: nil))
next reply: ok(QueryResult(columns: [SqlColumn(name: "one", index: 0)], rows: [SqlRow(columns: ["one"], values: [SqlValue.int(1)])], rowsAffected: 1, lastInsertId: nil))
```

`LISTEN` succeeds, and the driver throws `a wren` away. The Redis driver is more honest and refuses `SUBSCRIBE`. There a program has to open its own connection and read the protocol by hand.

So a web page that should show news asks the database every second, or the program gains a message broker. Those who write the listener themselves meet the same traps in every language: messages lost while reconnecting, a queue that grows without end, a connection that died hours ago. The [prior art](#prior-art) is mostly a list of these.

## Guide-level explanation

### A page that shows news from PostgreSQL

People report birds. Every open page shows the last five, whichever server took the report.

```finch,ignore
import http
import io
import postgres
import process
import pubsub
import sql
import tasks

func newest<D: sql.SqlExecutor>(_ db: D) -> Result<String, sql.SqlError> {
    let birds: [String] = db.withRows("SELECT bird FROM sightings ORDER BY id DESC LIMIT 5", params: []) { rows in
        var birds: [String] = []
        for row in rows { birds = birds.appending((row?).text("bird")?) }
        return .ok(birds)
    }?
    return .ok(birds.join(", "))
}

func broken<E: Display>(_ error: E) -> IOError { .other(f"{error}") }

func routes<D: sql.SqlExecutor, M: pubsub.MessageSource>(_ db: D, _ feed: M) -> Result<http.Router, http.HttpError> {
    http.Router.builder()
        .answer(.get, "/live") { _ in
            http.Answer.events { page in
                feed.withMessages(from: "sightings", mapError: broken) { events in
                    for event in events {
                        // Whatever happened, show what is true now.
                        _ = event?
                        page.send(newest(db).mapError(broken)?)?
                    }
                    return .ok(())
                }
            }
        }
        .post("/sightings/{bird}") { route in
            let bird = route.pathParam("bird") ?? ""
            let saved = sql.withTransaction(db) { tx in
                tx.execute("INSERT INTO sightings (bird) VALUES ($1)", params: [.text(bird)])?
                return postgres.notify(tx, channel: "sightings", bird)
            }
            return if saved.isOk { http.Response.ok("saved") } else { http.Response.text(500, "not saved") }
        }
        .build()
}

func main() -> Result<Void, http.HttpError> {
    let config = postgres.PostgresConfig.connect(
        host: "127.0.0.1", port: 5432, user: "birds", password: process.envVar("DB_PASSWORD") ?? "", database: "birds")
    let db = postgres.PostgresPool.create(config, maxConnections: 10)
    let server = http.Server.bind("127.0.0.1:8080", maxInFlight: 1000)?
    return server.serve(routes(db, db)?, until: tasks.Cancellation())
}
```

- **Sending.** `postgres.notify` works on everything that can run SQL. Inside `withTransaction` the message goes out only with the commit. After a rollback nobody hears it.
- **Starting without a gap.** The first event is `.refresh(.started)`. It comes when the server has confirmed that it listens. Load the state *then*, and nothing can fall between loading and listening.
- **After a gap.** If the connection breaks, Finch connects again, listens again and sends `.refresh(.reconnected)`. The same line of the loop repairs the page.
- **Leaving.** When the browser goes away, `http` cancels the block, and the subscription ends with it. There is nothing to unsubscribe.

A message is a hint to look, and the table has the truth. Send the id of a row and not the row itself.

### A chat over Redis

Here no table has the truth. The program can only say that something may be missing.

```finch,ignore
import http
import process
import pubsub
import redis
import tasks
import websocket

enum ChatError: Debug { case feed(pubsub.PubSubError); case screen(websocket.WebSocketError) }

func show<M: pubsub.MessageSource>(_ feed: M, _ room: String, on screen: websocket.Sender) -> Result<Void, ChatError> {
    feed.withMessages(from: room, mapError: { e in ChatError.feed(e) }) { events in
        for event in events {
            let line = match event? {
                case .refresh(.started) => f"* you are in {room}"
                case .refresh(_) => "* some lines may be missing here"
                case let .message(line) => line
            }
            screen.send(line).mapError { e in ChatError.screen(e) }?
        }
        return .ok(())
    }
}

func chat<S: redis.KvStore, M: pubsub.MessageSource>(
    _ store: S, _ feed: M, _ room: String, _ channel: websocket.Connection
) -> Result<Void, websocket.WebSocketError> {
    let screen = channel.sender()?
    let left = tasks.Cancellation()
    withScope { scope in
        scope.spawn {
            let shown = tasks.withCancellation(left) { show(feed, room, on: screen) }
            // The room cannot be heard any more, so end the conversation. The page connects again.
            if case .err(.operation(_)) = shown { _ = screen.requestClose() }
        }
        while case let .ok(.text(line)) = channel.receive() {
            if store.publish(room, line).isErr { _ = screen.send("* not sent: " + line) }
        }
        left.cancel()
    }
    return .ok(())
}

func routes<S: redis.KvStore, M: pubsub.MessageSource>(_ store: S, _ feed: M) -> Result<http.Router, http.HttpError> {
    http.Router.builder()
        .upgrade("/chat/{room}") { route in
            let room = "chat:" + (route.pathParam("room") ?? "")
            return websocket.accept(route.request) { channel in chat(store, feed, room, channel) }
        }
        .build()
}

func main() -> Result<Void, http.HttpError> {
    let config = redis.RedisConfig.connect(host: "127.0.0.1", port: 6379)
    let store = redis.RedisPool.create(config, maxConnections: 10)
    let server = http.Server.bind("127.0.0.1:8080", maxInFlight: 1000)?
    return server.serve(routes(store, store)?, until: tasks.Cancellation())
}
```

A guest with a bad network reads slowly. Its queue fills, is dropped, and it sees "some lines may be missing". Everybody else sees every line. To keep lines, write them to a table or a Redis stream as well, and load them at each `.refresh`.

### A mistake

```finch,ignore
sql.withTransaction(db) { tx in
    tx.withMessages(from: "sightings") { events in ... }
}
```

This returns an error before the block runs. Proposed text: `cannot listen inside a transaction, because the block would keep it open. Call withMessages on the pool outside`.

### Testing without a server

`pubsub.InMemoryChannels` is a `MessageSource`, as `InMemoryKvStore` is a `KvStore`. `publish` sends, and `interrupt()` does what a lost connection does. This test of `newest` plays a gap:

```finch,ignore
func birdsSeen() -> Result<[String], sql.SqlError> {
    let db = sqlite.SqliteDb.openInMemory()?
    db.execute("CREATE TABLE sightings (id INTEGER PRIMARY KEY, bird TEXT NOT NULL)")?
    let feed = pubsub.InMemoryChannels()
    return feed.withMessages(from: "sightings", mapError: { e in sql.SqlError.connection(f"{e}") }) { events in
        var shown: [String] = []
        for event in events {
            let event = event?
            shown = shown.appending(newest(db)?)
            if event == .refresh(.reconnected) { break }
            if event == .refresh(.started) {
                db.execute("INSERT INTO sightings (bird) VALUES ('wren')")?
                feed.publish("sightings", "wren")
            } else {
                // Its message gets lost.
                db.execute("INSERT INTO sightings (bird) VALUES ('robin')")?
                feed.interrupt()
            }
        }
        return .ok(shown)
    }
}

@Test
func aPageCatchesUpAfterAGap() { #expect(birdsSeen() == .ok(["", "wren", "robin, wren"])) }
```

`InMemoryKvStore` implements both traits, so a chat test needs one object. SQLite has no `NOTIFY`, so `postgres.notify` returns an error there. A test of the `POST` route uses `MockSqlDb` or a real server.

## Reference-level explanation

### Signatures

```finch,ignore
// module pubsub
pub enum Refresh: Equatable, Debug {
    case started        // the first event
    case reconnected    // the connection was lost
    case tooSlow        // this loop was too slow, and its queue was dropped
    case notText        // Redis sent bytes that are not UTF-8
}
pub enum Event: Equatable, Debug { case refresh(Refresh); case message(String) }

pub enum PubSubError: Equatable, Debug {    // and Display
    case connection(String)     // no connection within the limit of the pool
    case refused(String)        // login, permission or channel name
    case unsupported(String)    // a pooler in between, or inside a transaction
    case closed                 // the pool was closed
}

pub trait MessageSource: Send {
    func withMessages<T, E>(
        from channel: String, mapError: ((PubSubError) -> E) & Send, _ body: (Messages<E>) -> Result<T, E>
    ) -> Result<T, E>
    // And the same without mapError:, where the block fails with PubSubError.
}

// PostgresPool, RedisPool, InMemoryChannels and InMemoryKvStore implement MessageSource.
// module postgres
pub func notify<D: sql.SqlExecutor>(_ db: D, channel: String, _ message: String) -> Result<Void, sql.SqlError>
impl PostgresPool { pub func listening(with direct: PostgresConfig) -> PostgresPool }
// module redis, in trait KvStore
func publish(_ channel: String, _ message: String) -> Result<Void, RedisError>
```

`withMessages` has the form of `withRows`: a block, items that are `Result`s, and `mapError:`. The trait has one method, and both programs above use it. There is no trait for sending, because no generic function needs one. `publish` does not return the number of receivers that Redis reports. It counts connections and not loops, so with one connection for each process it would mislead.

### Order and loss

1. The block starts after the server has confirmed. If that fails, `withMessages` returns the error and the block does not run.
2. `.refresh(why)` means: *you are listening now, and messages before this may be missing.*
3. Between two `.refresh` events, a loop gets every message of its channel, once, in the order of the server.
4. The loop ends only by `break`, by cancellation or with one last `.err`. That comes when the pool closes, a right is taken away, or no new connection works within the pool's open limit (`openingAtMost`, 30 seconds). Between tries it waits, from 20 ms up to 1 second.
5. A state that was loaded after `.refresh` can already contain the next messages. Handlers have to tolerate a repeat.

### One connection, and who reads it

The pool opens one listening connection for the first subscriber and closes it after the last. It comes **on top of** `maxConnections`, so listeners cannot use up the places for statements, and a loop can use the pool freely.

Finch has no background tasks. So each `withMessages` starts a child task in its own scope, and **these children take turns as the reader**. One reads for everybody, and the others wait. When it leaves, the next goes on. This works because `WireStream.consume` takes a message whole or not at all. A loop that is busy never stops the reading, because its child reads and not the loop.

Three rules came out of the prototype:

- **A cancelled reader can have messages in its hands that not everyone has yet.** The next reader sees a flag, treats the connection as lost, and everyone gets `.refresh(.reconnected)`. When a block ends normally this cannot happen, because that only interrupts the wait for bytes.
- **Cleanup may not wait**, so a cancelled subscriber only marks itself as gone. The next subscriber that comes or goes sweeps the table and sends `UNLISTEN`. Until then the reader drops what arrives.
- **The last one closes the connection**, also when it is cancelled. An open listener that nobody reads is dangerous for PostgreSQL (see [below](#limits-of-the-servers)). `connections` already has a close that cleanup may call, for TCP and for TLS over it. A custom dialer cannot offer that, and its connection stays open until the next subscriber or until the pool closes.

What we reuse from `connections`: the driver's way to open and log in, `WireStream` and the limits of `Pool`. `Link` and `Turns` do not fit. They give the connection to one request at a time, and here messages come without a request.

**Silence.** After 15 seconds without a byte the reader sends `SELECT 1` or `PING`. Without an answer in 5 seconds the connection counts as lost. A firewall that drops idle connections would otherwise go unnoticed.

### Slow loops and memory

Each subscriber has a queue of at most **256 messages and 1 MiB**. If a message does not fit, the queue is dropped and `.refresh(.tooSlow)` takes its place, followed by that message. The state has to be loaded again anyway, so old messages would only cost time. A single message above 1 MiB, which only Redis allows, waits alone in the queue. The text is stored once for all subscribers.

The two buffers that exist do not fit. `buffer(capacity:)` lets the producer wait, and here that would hold up everybody and then the server. `latest()` drops values without saying so.

There is no setting for the size. A loop that cannot keep up with 256 messages needs the reload, not a longer queue.

### Whole machine

- **Parallel use:** any number of tasks on any core can subscribe, publish and use the pool. Reading is one task's work, because one socket has one order. The loops run in parallel.
- **Tasks move:** nothing is tied to a thread. The reader's place is a permit.
- **One worker or many:** order, loss and cancellation are the same. Which child reads is not fixed.
- **Bounded memory:** the queues above, and one read buffer.

### Limits of the servers

| | PostgreSQL | Redis and Valkey |
| --- | --- | --- |
| Goes out | At commit | At once, or at `EXEC` |
| Same message twice in one transaction | Arrives **once** | Arrives twice |
| Reaches | One database | The whole server. The database number does not count |
| Largest message | 7,999 bytes. `notify` checks first | 512 MB *(from memory)* |
| Channel name | 1 to 63 bytes. Checked first | Any |
| Listener is too slow | The queue of the *server* fills (8 GB by default). Then **every `NOTIFY` fails**, also on other channels | The server closes the connection of the listener |
| A right is taken away | Has no rights for channels *(from memory)* | The connection is closed |

- **Names are exact.** Finch always quotes. `NOTIFY Birds` in `psql` means `birds`, so write `NOTIFY "Birds"` there or use small letters. PostgreSQL would cut a name of 64 bytes and only warn. Finch refuses it.
- **Do not count messages.** A trigger that notified for each of 1,000 inserted rows with the same text sent one message.
- **Channels are no protection.** Everyone who can log in to the PostgreSQL database can listen and send. Never put secrets in a message.
- **Many writers:** a transaction with `NOTIFY` takes a lock for the whole server while it commits, so such commits run one after the other. [Recall.ai](https://www.recall.ai/blog/postgres-listen-notify-does-not-scale) describes how that stopped their database. The guide should say so, and name Redis for that case.
- **RESP2 and RESP3** behave the same, because the connection does nothing else.
- **Redis Cluster:** ordinary channels reach every node, so listening on one is enough.
- **Patterns and shard channels are refused** in the first version. `withMessages(from: "chat:*")` listens to the channel with exactly this name. `SSUBSCRIBE` needs a client that knows which node has which slot, and ours does not.

### PgBouncer and other poolers

With `pool_mode=transaction`, PgBouncer accepts `LISTEN`, answers with success, **and no message ever comes**. No error tells the program. So the driver compares two numbers when it opens the listening connection: the process number from the login and `pg_backend_pid()`. If they differ, something sits in between, and `withMessages` returns `.unsupported`. Proposed text: `a pooler is between this program and PostgreSQL, and most of them lose notifications. Give the direct address with listening(with:)`.

```finch,ignore
let db = postgres.PostgresPool.create(throughPooler, maxConnections: 10).listening(with: direct)
```

The check cannot tell `session` mode apart, where listening works. There the program has to name an address too. Sending works through every pooler.

### Text only

A message is a `String`. A program that wants JSON writes `json.decode(text)`, and decides itself what a bad message means. A channel with a type would have to decide that for everyone, for messages that any other program can send.

## Drawbacks

- **Two events where people expect one.** A loop must handle `.refresh`. The compiler insists on it, which is the point.
- **A gap makes everyone load at once.** With 1,000 open pages, 1,000 queries wait for the pool's places. They are bounded, but the database feels it.
- **One cancelled reader can cost everybody a reload.** In the prototype this happened zero or one time in about 200 changes of the reader, under constant cancelling.
- One more connection for each process and pool.
- A pooler in session mode is refused although it would work.

## Rationale and alternatives

| Alternative | Why not |
| --- | --- |
| **Do nothing** | Asking every second works, and costs a query for each page and second. `LISTEN` would go on to lose messages silently. |
| **A package outside the library** | It cannot reach the pool, its login or the safe close. The prototype had to take the PostgreSQL stream from the dialer by a trick. |
| **Connect again silently**, as most clients do | The page shows old data and nobody knows. |
| **End the loop at each gap** | Honest and simple. But then every program writes the reconnect loop with its pauses, and one gap ends every open page. |
| **`.missed` for gaps only**, and the block starts listening | Two places load the state. The first is easy to put *before* the subscription, and then messages get lost between. |
| **A callback for each message** | No `break`, no `?`, and the question which task runs it. |
| **A connection from the pool for each subscriber** | Ten open pages would use up a pool of ten. |
| **A `Listener` object with `open` and `close`** | A second thing to own and to pass around. The pool already lives as long as the program. |
| **Several channels in one call** | Then each event needs its channel. Two subscriptions cost no more, since they share the connection. |

## Prior art

| System | What it does | What it teaches |
| --- | --- | --- |
| **PostgreSQL** | [Tells listeners](https://www.postgresql.org/docs/current/sql-listen.html) to listen and commit first, and load the state then | `.started` puts this order into the API. |
| **sqlx**, Rust | [`PgListener.recv`](https://github.com/launchbadge/sqlx/blob/b509740f5f65c31547f9565ffbb69809926abdda/sqlx-postgres/src/listener.rs) reconnects silently. `try_recv` returns `None` after a loss. The buffer has no limit | The short call is the one that hides the loss. We have only the honest one. |
| **pgxlisten**, Go | [One connection](https://github.com/jackc/pgxlisten/tree/12b92425684cf6e840d0133331244909a7ca5cc5), and a `BacklogHandler` that runs after each `LISTEN`, also after a reconnect | Closest to `.refresh`. It is optional there, and handlers block each other. |
| **Postgrex**, Elixir | [Documents](https://github.com/elixir-ecto/postgrex/blob/46a77a5b3128d8341a95d8d56048446d215d6a40/lib/postgrex/notifications.ex) listen, load, handle. Reconnecting is off by default, because listeners [do not learn of the gap](https://github.com/elixir-ecto/postgrex/issues/637) | With the gap in the type, reconnecting can be the default. |
| **psycopg**, Python | [`notifies()`](https://github.com/psycopg/psycopg/blob/0717fedfbcfe4b5dafa49ebab1a7669e583a1163/docs/advanced/async.rst) lost messages that came before the loop started. The fix [leaked memory](https://github.com/psycopg/psycopg/issues/1091) | Queue from the first moment, and bound the queue. |
| **node-postgres** | An event on the client. [Listening stops](https://github.com/brianc/node-postgres/issues/967) after a while without an error | Check a silent connection. |
| **go-redis** | [Resubscribes, a queue of 100, drops a message](https://github.com/redis/go-redis/blob/dd653819f7b2dd75b462fb3b8f0feb31b1b3bc22/pubsub.go) after 60 seconds. A separate channel type shows reconnects | The same parts as here, but one has to know the second type. |
| **redis-py, ioredis** | [Subscribe again](https://github.com/redis/redis-py/blob/c1cf11f90790154ce94d09da017d3a52b89c7615/docs/advanced_features.rst) by themselves and do not report it ([ioredis](https://github.com/redis/ioredis/blob/e78c40229f93568532b5112729603955fce07e02/README.md)) | Popular, and wrong for a page that shows state. |
| **redis-rs, Lettuce** | [Channels without a limit](https://github.com/redis-rs/redis-rs/blob/beae89b8cf8880bb69520421cdba8a68344efda3/redis/src/aio/pubsub.rs). [Listeners on the network thread](https://github.com/redis/lettuce/blob/b81790e1ba906c20bd89145d268edbc34fb9c322/docs/user-guide/pubsub.md) that must not block | Neither memory nor the reader may depend on the slowest loop. |
| **Phoenix.PubSub** | [`subscribe(name, topic)`](https://github.com/phoenixframework/phoenix_pubsub/tree/95702aad6413e8777fa857f92c8bb4a64bbdfd1c), and an adapter for the transport | One shape for several servers is enough for a whole framework. |
| **NATS** | [`slow consumer, messages dropped`](https://github.com/nats-io/nats.go/blob/bb9a25c942474374633a637d20d6399785a647e8/nats.go) with a limit for each subscription | Bound each one, and tell it. |
| **Ably** | After about two minutes a client gets `attached` with [`resumed` false](https://ably.com/docs/connect/states) | Even a service that stores messages needs a word for a gap. |
| **Tokio** | [`broadcast`](https://github.com/tokio-rs/tokio/blob/5b726c6fd0b058af3664fbbfd5fa20a75ebb73be/tokio/src/sync/broadcast.rs) returns `Lagged(n)` and goes on | The loss is an item of the loop, and the loop survives. |

The small task, "show each sighting and miss nothing", from the documentation and not run:

```go
// pgxlisten
listener := &pgxlisten.Listener{Connect: connect}
listener.Handle("sightings", handler) // HandleNotification, and optionally HandleBacklog
return listener.Listen(ctx)
```

```rust
// sqlx
let mut listener = PgListener::connect_with(&pool).await?;
listener.listen("sightings").await?;
loop {
    reload().await?;
    while let Some(message) = listener.try_recv().await? { show(message.payload()); }
}
```

## Verification

- **In memory:** a scripted server on `MemoryNetwork` cuts the connection before, inside and after each reply and message. For each cut, the loop gets every message or a `.refresh`.
- **Churn:** subscribers come, go and are cancelled all the time, while one that stays checks numbered messages for a silent gap. One found gap stops the design. Run with 1 and with many workers.
- **Memory:** a loop that sleeps while 1,000,000 messages pass, with a fixed limit for the process.
- **Real servers:** PostgreSQL 15 and 19, Redis, Valkey and PgBouncer in both modes. End the listener on the server, take away a right, stop the server for longer than the limit.
- **Leaks:** after the last subscriber left or was cancelled, the server shows no listening connection.

## Plan

| Step | Work | Go on when |
| --- | --- | --- |
| 1 | *Done.* `postgres.notify` and `KvStore.publish`. `LISTEN` on a connection or pool returns an error that names `withMessages` | Useful alone, to tell programs in other languages. The error text comes with step 4 |
| 2 | *Done.* Module `pubsub`: types, trait, queue, `InMemoryChannels` | The test above passes |
| 3 | *Done.* The shared reader, and Redis on it | Churn finds no silent gap |
| 4 | *Done.* PostgreSQL, the check for poolers and `listening(with:)` | The same tests pass |
| 5 | *Done.* A guide chapter with both programs, run by CI | |

Each step can land alone. No change to the compiler or the runtime is needed.

### What was built differently

- **Two errors have another text.** The block that keeps a connection can also be `withConnection`, so the text says so: `the block around this call has a connection of the pool, as in a transaction, and would keep it. Call withMessages outside of that block`.
- **A cancelled subscriber is swept by the reader too**, at the next message or sign of life, and not only when the next one comes or goes.
- **`LISTEN` as a statement** is found by the name that the server gives each finished statement (`CommandComplete`), and not in the SQL text. The driver sends `UNLISTEN *` in the same turn. PostgreSQL names no statement that runs inside a function or a `DO` block, so a `LISTEN` there stays unnoticed.
- **The race of the prototype is gone.** Who arrives while the last one leaves gets `.refresh(.started)` only.
- `.refresh` events in a row become one. If the first event of a slow loop is still unread, it stays `.started`.

## Unresolved questions

- **Should `.refresh` be the first event and come after every gap, so that one place loads the state?** I recommend yes. It is the main decision here.
- **Should the pool own the listening connection, one on top of `maxConnections`?** I recommend yes.
- **Should a full queue be dropped and announced, with fixed limits of 256 messages and 1 MiB?** I recommend yes.
- **Should listening through any pooler be refused, although session mode would work?** I recommend yes. A wrong refusal is an error on the first day, and a wrong permission is silence.
- **Should the first version have only text, exact channel names and one channel for each call?** I recommend yes.
- **Should `LISTEN` through `execute` become an error?** I recommend yes, since it can only lose messages.

## Future possibilities

- Redis patterns, as a call of their own whose events name the channel.
- Folding: a loop that only reloads could take all waiting messages as one.
- Redis streams, which keep messages. They answer another question, "who has done this job".
- Delivering without waiting inside the reader, so that a cancelled reader costs nobody a reload.

## What was checked

**Run** on one Linux arm64 machine (10 cores, other work running), with small programs that show every message of the server:

- *PostgreSQL 19.0 and 15.20:* sending at commit, rollback and savepoint, folding, 7,999 and 8,000 bytes, names of 63 and 64 bytes, `NOTIFY` in a read-only transaction (allowed), messages that arrive between `LISTEN` and its answer, an ended listener.
- *PostgreSQL 19.0 only:* a listener that does not read, with the queue set to 64 pages. After 464 messages of 7.9 kB every `NOTIFY` failed with `too many notifications in the NOTIFY queue`. Other writes went on. PgBouncer 1.26.1 in both modes, with the process numbers.
- *Redis 8.12.2 and Valkey 9.2.2:* RESP2 and RESP3, `MULTI`, bytes, rights, patterns, shard channels without a cluster, and a listener that does not read, with a limit of 1 MB. The server closed its connection after about 420 messages of 10 kB, and the publisher never waited.
- *The program under Motivation.*

**A prototype** of about 460 lines at `e1714612`, over the public API, against Redis 8.12.2 and PostgreSQL 19.0, three runs of an optimized build:

| Check | Result, for both servers |
| --- | --- |
| Two subscribers, the first leaves | The other got every message |
| 1,000 messages, one loop stands still, one is quick | `started`, `tooSlow`, then the last one. The quick one got 1,000 |
| The server ends the connection, and a message is sent after `.refresh` | It arrived |
| 200 subscribers on 20 channels | One connection, 200 messages |
| 5,000 numbered messages while 8 tasks subscribe and are cancelled | No silent gap. Redis announced one gap in each run, PostgreSQL none |

Both guide programs ran on the prototype once, with real HTTP and WebSocket clients, and so did the test. They differed from the text in three ways: the feed was an object of its own and not the pool, `publish` and `notify` were in the program, and a test program took the place of `main`. The programs exactly as printed here also compile, against stand-ins for the calls that do not exist yet.

**The prototype does not have** the limit in bytes, `notText`, the check for poolers, `listening(with:)`, or the close after the last cancelled subscriber. Its connection then stayed open until the next one came. It also has a race: a subscriber that arrives while the last one closes the connection gets one `.refresh(.reconnected)` too many. Step 3 has to solve this under the lock of the table.

**Only read:** the lock at commit, the default queue of 8 GB, Redis Cluster and all other clients.

**Guessed:** that 256 messages, 1 MiB, 15 and 5 seconds are good values. That other poolers also show a different process number.

**Not tried:** macOS, x64, one worker, a real network failure, TLS, memory over a long time, speed.

## References

- PostgreSQL: [`NOTIFY`](https://www.postgresql.org/docs/current/sql-notify.html), [`LISTEN`](https://www.postgresql.org/docs/current/sql-listen.html), [`async.c`](https://github.com/postgres/postgres/blob/f67393857971a74cdbf3335e8231ee9c2a973598/src/backend/commands/async.c)
- [PgBouncer features](https://www.pgbouncer.org/features.html)
- Redis: [Pub/Sub](https://redis.io/docs/latest/develop/pubsub/), [limits of output buffers](https://redis.io/docs/latest/develop/reference/clients/)
- [RFC 0023 on reading rows](0023-streaming-queries.md), whose `withRows` is the model for `withMessages`
- [SQL and Redis in the guide](../../guide/src/stdlib/sql-and-redis.md)
