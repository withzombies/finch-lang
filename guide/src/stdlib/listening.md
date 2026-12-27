# Listening for messages

[API reference](../api/pubsub.md) · [SQL and Redis](sql-and-redis.md)

PostgreSQL and Redis can tell a program that something happened. PostgreSQL calls this
`NOTIFY`, and Redis calls it `PUBLISH`. With the module `pubsub` a program listens to both in
the same way: `withMessages` on a pool.

Both servers forget a message that nobody hears. So a loop receives two things: messages, and
`.refresh` when some may be missing. **Load your state at `.refresh`, and only there.** It is
always the first event, and it comes again after each gap.

## A page that shows news

People report birds. Every open page shows the last five, whichever server took the report.

```finch,no_run
import http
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

- **Sending.** `postgres.notify` works on everything that runs SQL. Inside `withTransaction` the
  message goes out only with the commit. After a rollback nobody hears it.
- **Starting.** `.refresh(.started)` comes when the server has confirmed that it listens. The
  state is loaded after that, so nothing falls between loading and listening.
- **After a gap.** If the connection breaks, Finch connects again, listens again and sends
  `.refresh(.reconnected)`. The same line of the loop repairs the page.
- **Leaving.** When the browser goes away, `http` cancels the block, and the subscription ends
  with it. There is nothing to unsubscribe.

A message is a hint to look. The table has the truth. Send the id of a row and not the row.

## A chat over Redis

Here no table has the truth. The program can only say that something may be missing.

```finch,no_run
import http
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

A guest with a bad network reads slowly. Its messages pile up, are dropped, and it sees "some
lines may be missing". Everybody else sees every line. To keep the lines, write them to a table
or a Redis stream as well, and load them at each `.refresh`.

## What the events mean

| Event | Meaning |
| --- | --- |
| `.refresh(.started)` | You are listening. Always the first event |
| `.refresh(.reconnected)` | The connection was lost, and there is a new one |
| `.refresh(.tooSlow)` | The loop was too slow, and the messages that waited were dropped |
| `.refresh(.notText)` | Somebody sent bytes that are not UTF-8, which only Redis allows |
| `.message(text)` | One message |

Between two `.refresh` events a loop gets every message of its channel once, in the order of the
server. A state that you load after `.refresh` can already contain the next messages, so tolerate
a repeat.

The block starts only if the server lets you listen. Otherwise `withMessages` returns the error.
Later the loop ends with one `.err` if the pool closes, a right is taken away, or no new
connection works within the limit of `openingAtMost`, which is 30 seconds. Until then it tries
again after 20 milliseconds, and then after longer pauses of up to a second. After 15 seconds
without a byte Finch asks the server for a sign of life, and gives up the connection if none
comes within 5 seconds.

An error in the block of another type needs `mapError:`, as for
[`withRows`](sql-and-redis.md#read-rows-one-at-a-time).

## One connection for all

A pool opens **one** connection for all its loops, on top of `maxConnections`. It opens for the
first loop and closes after the last. A loop takes no place in the pool, so it can run
statements while it listens, as the page above does.

A slow loop never holds up another one. Up to 256 messages and 1 MiB of text wait for each
loop. If the next one does not fit, all of them are dropped and `.refresh(.tooSlow)` takes their
place, followed by that message. A single larger message waits alone.

If a loop is cancelled while its task delivers messages for the others, nobody knows who has
them. Then all get `.refresh(.reconnected)`. This is rare, but it makes every page load at once.

A loop inside `sql.withTransaction` would keep the transaction open for as long as it listens. So
this returns an error, and so does listening inside `withConnection`:

```finch
import postgres
import sql
# import pubsub

func wrong(_ db: postgres.PostgresPool) -> Result<String, sql.SqlError> {
    sql.withTransaction(db) { tx in
        // Returns `.unsupported` and does not run the block.
        tx.withMessages(from: "sightings", mapError: { e in sql.SqlError.connection(f"{e}") }) { _ in .ok("") }
    }
}
```

A pool that only reads is not a `MessageSource`:

```finch,compile_fail
import postgres
import pubsub

func hear(_ pool: postgres.PostgresReadPool) -> Result<Int, pubsub.PubSubError> {
    pool.withMessages(from: "sightings") { _ in .ok(1) }
}
```

## Testing without a server

`pubsub.InMemoryChannels` is a `MessageSource` too. `publish` sends, and `interrupt()` does what
a lost connection does. This test of `newest` plays a gap:

```finch
import pubsub
import sql
import sqlite

func newest<D: sql.SqlExecutor>(_ db: D) -> Result<String, sql.SqlError> {
    let birds: [String] = db.withRows("SELECT bird FROM sightings ORDER BY id DESC LIMIT 5", params: []) { rows in
        var birds: [String] = []
        for row in rows { birds = birds.appending((row?).text("bird")?) }
        return .ok(birds)
    }?
    return .ok(birds.join(", "))
}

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
#
# assert(birdsSeen() == .ok(["", "wren", "robin, wren"]))
```

`redis.InMemoryKvStore` is a store and a `MessageSource` at once, so a test of the chat needs one
object. SQLite cannot notify, so `postgres.notify` returns an error there.

## What the servers do

| | PostgreSQL | Redis and Valkey |
| --- | --- | --- |
| A message goes out | With the commit | At once, or at `EXEC` |
| The same message twice in one transaction | Arrives **once** | Arrives twice |
| It reaches | One database | The whole server, whatever the database number |
| Largest message | 7,999 bytes | 512 MB |
| Channel name | 1 to 63 bytes | Any |

- **Names are exact,** also their case. `NOTIFY Birds` in `psql` means `birds`, so write
  `NOTIFY "Birds"` there. A `*` has no special meaning, because `withMessages` listens to one
  channel.
- **Do not count messages.** A trigger that sends the same text for 1,000 rows sends it once.
- **Channels are no protection in PostgreSQL.** Everyone who can log in to the database can
  listen and send. Put no secrets in a message.
- **Many writers.** A PostgreSQL transaction that notifies takes a lock for the whole server
  while it commits, so these commits run one after the other. If it also stores rows, each one
  waits for the disk alone. In one test 16 connections inserted single rows: about 20,000 a second
  without a message, 13,000 with `notify` as a statement of its own after the insert, and 4,000
  with both in one transaction. So with many writers, notify after the commit. A crash in between
  then loses the message, and the loop that listens should also look at the table every now and
  then. If many tasks notify all the time, use Redis.
- **Redis does not say who heard it.** `publish` returns nothing, because the number that Redis
  answers counts connections and not loops.

## PgBouncer and other poolers

With `pool_mode=transaction`, PgBouncer answers `LISTEN` with success, **and no message ever
comes**. So Finch checks the address when it opens the listening connection. If something sits in
between, `withMessages` returns `.unsupported`. Give the pool the direct address for listening:

```finch
import postgres

func birds(through pooler: postgres.PostgresConfig, at direct: postgres.PostgresConfig) -> postgres.PostgresPool {
    postgres.PostgresPool.create(pooler, maxConnections: 10).listening(with: direct)
}
```

Finch cannot tell PgBouncer's `session` mode apart, where listening would work, and refuses it
too. Sending works through every pooler.

## `LISTEN` as a statement

`LISTEN` through `execute`, or any other call that runs a statement, is an error. Its messages
would arrive on a connection where nobody looks for them. Finch undoes it before the next
statement runs. PostgreSQL does not report a `LISTEN` that runs inside a function or a `DO`
block, so Finch cannot see that one, and its messages are lost.

`SUBSCRIBE` through a Redis command is an error as well. For patterns, shard channels and
`MONITOR` you can [read the stream yourself](sql-and-redis.md#redis-resp2resp3-client--pool-import-redis).
