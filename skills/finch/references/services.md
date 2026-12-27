# HTTP and WebSocket services in Finch

Read this before writing a server. The full chapters are
[TLS and HTTP](https://github.com/withzombies/finch-lang/blob/main/guide/src/stdlib/tls-and-http.md)
and [WebSockets](https://github.com/withzombies/finch-lang/blob/main/guide/src/stdlib/websocket.md).

## Serve JSON

Build the router in a function, so tests can call it without a socket.
Handlers run at the same time. Capture an actor, a pool or fixed values.

```finch
import http
import tasks

struct Reply: Encode, Decode, Equatable { let visits: Int }

actor Visits { var count: Int = 0 }
impl Visits {
    func next() -> Int {
        self.count += 1
        return self.count
    }
}

func routes() -> Result<http.Router, http.HttpError> {
    let visits = Visits()
    return http.Router.builder()
        .get("/health") { _ in http.Response.ok("ready") }
        .post("/visits/{page}") { route in
            guard let page = route.pathParam("page"), page != "secret" else { return http.Response.statusOnly(404) }
            return http.Response.json(200, Reply(visits: visits.next())).unwrapOr(http.Response.statusOnly(500))
        }
        .build()
}

func main() -> Result<Void, http.HttpError> {
    let server = http.Server.bind("127.0.0.1:0", maxInFlight: 64)?
    let stop = tasks.Cancellation()
    let router = routes()?
    par let serving = server.serve(router, until: stop)
    let client = http.clientWithTransport(http.GreenHttp1Transport.direct())
    let reply = client.get(f"http://127.0.0.1:{server.localPort()}/health")
    stop.cancel()
    serving?
    precondition((reply?).status == 200)
    return .ok(())
}

@Test
func countsVisits() {
    let router = #require(routes())
    #expect(router.handle(http.Request.post("/visits/home")).status == 200)
}

@Test
func answersOverAConnection() {
    let reply = http.withServer(#require(routes())) { address in http.get(address + "/health") }
    #expect(#require(#require(reply)).status == 200)
}
```

- In a real program, stop on a signal with
  `process.withSignalCancel([.terminate, .interrupt]) { stop in server.serve(router, until: stop) }`.
  Its error is `process.SignalError<http.HttpError>`, so return that from
  `main` or use `mapError`.
- Read a body with `route.request.bodyText()`. In a test, send one with
  `http.Request.post("/orders").withText(body)`.
- `route.request.peer` is the client's address. Behind a proxy it is the
  proxy, so trust `X-Forwarded-For` only from a peer you run.
- `maxInFlight` bounds open connections. Keep it well below `ulimit -n`.
  A client has `readTimeout` to send its headers, 30 seconds by default,
  and `bodyTimeout` for each 16 KiB of its body, 60 seconds by default.
  Requests get `grace` to finish
  after a stop, 5 seconds by default.
- For `https://` and `wss://`, pass `tls: .some(tls.TlsServerConfig.fromPem(certPem: cert, keyPem: key))`
  to `http.Server.bind`, or put a proxy in front.
- Read the URL of a hosted database with `postgres.PostgresConfig.parse(url)?`,
  `mysql.MySqlConfig.parse(url)?` or `redis.RedisConfig.parse(url)?`. Every `sslmode` that
  requires TLS checks the certificate. A private authority needs `withTls`.
- PostgreSQL logins over TLS use channel binding if the server offers it. `channel_binding=require` in
  the URL, or `.withChannelBinding(.require)`, refuses a server without it. Write
  `channel_binding=disable` only for a proxy that ends TLS itself or an Ed25519 certificate.
- Postgres and MySQL connect in plaintext by default. Across a network add
  `.withTls(connections.WireTlsPolicy.verified(serverName: host))`. `RedisConfig` has the same.

## Accept WebSockets

```finch
import http
import tasks
import time
import websocket

actor Room {
    var nextId: Int = 0
    var members: [Int: websocket.Sender] = [:]
}

impl Room {
    func join(_ member: websocket.Sender) -> Int {
        self.nextId += 1
        self.members[self.nextId] = member
        return self.nextId
    }
    func leave(_ id: Int) { self.members = self.members.removing(id) }
    func everyone() -> [websocket.Sender] { self.members.values() }
}

func share(_ text: String, in room: Room) {
    withScope { scope in
        for member in room.everyone() {
            scope.spawn { _ = tasks.withTimeout(time.Duration.seconds(1)) { member.send(text) } }
        }
    }
}

func relay(_ channel: websocket.Connection, in room: Room) -> Result<Void, websocket.WebSocketError> {
    while case let .text(text) = channel.receive()? {
        share(text, in: room)
    }
    return .ok(())
}

func converse(_ channel: websocket.Connection, in room: Room) -> Result<Void, websocket.WebSocketError> {
    let id = room.join(channel.sender()?)
    // Leave before an error ends the conversation.
    let ended = relay(channel, in: room)
    room.leave(id)
    return ended
}

func main() -> Result<Void, http.HttpError> {
    let room = Room()
    let router = http.Router.builder()
        .upgrade("/chat") { route in
            websocket.accept(route.request) { channel in converse(channel, in: room) }
        }
        .build()?
    precondition(router.handle(http.Request.get("/chat")).status == 426)
    return .ok(())
}
```

- Receive in the block that owns the `Connection`. Other tasks send
  through `channel.sender()`.
- Each open connection holds a `maxInFlight` slot. Size it for clients
  that stay connected.
- Send to each member in its own task under `tasks.withTimeout`, as above.
  In a plain loop, one client that stops reading stalls the whole room. A
  timeout that interrupts a partly written message ends that connection.
- This loop ends at the first binary message. Match `.binary` to accept them.
- To decline an upgrade, return `.refused(http.Response.statusOnly(404))`.
- Browsers may connect only from the server's own origin. Pass
  `websocket.AcceptOptions(allowedOrigins: [...])` for other sites. Check
  credentials too, since other programs can omit `Origin`. A proxy must
  keep the public `Host`, or the origin check answers 403.
- An `HttpHandler` that wraps a router must forward `upgrade`, `begin` and
  `refused` as well as `handle`. Without `begin`, `receive` and `answer` routes
  answer 501.
- Send a large reply with `.answer(.get, path) { route in http.Answer.stream(contentType:) { out in ... } }`.
  Pass on write errors with `?`. After the first piece, a failure breaks the reply off.
- Send a file with `http.Answer.file(file, for: route.request, contentType: "video/mp4", etag: version)`.
  It handles ranges, `304` and `HEAD`. Open the file in the handler from a path that you chose.
  For one file that many clients ask for, open `io.SharedFile.open(path)` once and capture it in the handler.
- Send events to browsers with `http.Answer.events { events in events.send(text, event: name, id: id)? ... }`.
  Each open stream holds one place of `maxInFlight`. Clients that leave are noticed.

## Push changes to viewers

A request that changes something should not send to viewers itself, because
its scope waits for the slowest one. Give each viewer one sending task that
waits for a signal. A `Cancellation` works as a one-shot signal. Return it
with the value in one actor turn, so no change is missed.

```finch
import tasks
import time

struct Snapshot {
    let value: Int
    let changed: tasks.Cancellation
}

actor Feed {
    var value: Int = 0
    var changed: tasks.Cancellation = tasks.Cancellation()
}

impl Feed {
    func publish(_ value: Int) {
        self.value = value
        self.changed.cancel()
        self.changed = tasks.Cancellation()
    }
    func read() -> Snapshot { Snapshot(value: self.value, changed: self.changed) }
}

func wait(for changed: tasks.Cancellation) {
    let _: Result<Void, CancellationError<Never>> = tasks.withCancellation(changed) {
        while true { tasks.sleep(time.Duration.hours(1)) }
    }
}

func main() {
    let feed = Feed()
    let before = feed.read()
    withScope { scope in
        scope.spawn { feed.publish(7) }
        wait(for: before.changed)
    }
    precondition(feed.read().value == 7)
}
```

This keeps only the newest value. To deliver every change, keep a bounded
queue per viewer in the actor. In the connection block, spawn the sending
task and keep calling `receive()`. When either ends, cancel the other.

## Connect to a WebSocket

```finch
import websocket

func follow(_ url: String) -> Result<Void, websocket.WebSocketError> {
    return (websocket.connect(url)?).use { channel in
        while case let .text(text) = channel.receive()? { print(text) }
        return .ok(())
    }
}

func main() { precondition(follow("not a url").isErr) }
```

`receive` returns `.text`, `.binary` or `.closed`. When the server stops,
clients get close code 1001.

[The chat example](https://github.com/withzombies/finch-lang/tree/main/examples/websocket_chat)
has a server, a client and a test that talks to the server over real sockets.
