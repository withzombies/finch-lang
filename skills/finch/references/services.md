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
    guard let router = routes().ok() else {
        #expect(false)
        return
    }
    #expect(router.handle(http.Request.post("/visits/home")).status == 200)
}
```

- In a real program, stop on a signal with
  `process.withSignalCancel([.terminate, .interrupt]) { stop in server.serve(router, until: stop) }`.
- `maxInFlight` bounds open connections. Requests get `graceMs` to finish
  after a stop, 5 seconds by default.
- `http.Server` has no TLS. Put a proxy in front for `https://` and `wss://`.

## Accept WebSockets

```finch
import http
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

func relay(_ channel: websocket.Connection, in room: Room) -> Result<Void, websocket.WebSocketError> {
    while case let .text(text) = channel.receive()? {
        for member in room.everyone() { _ = member.send(text) }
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
- With many members, send to each in its own task under
  `tasks.withTimeout`, so a slow one cannot hold up the rest.
- Browsers may connect only from the server's own origin. Pass
  `websocket.AcceptOptions(allowedOrigins: [...])` for other sites. Check
  credentials too, since other programs can omit `Origin`.
- An `HttpHandler` that wraps a router must forward `upgrade` as well as
  `handle`.

[The chat example](https://github.com/withzombies/finch-lang/tree/main/examples/websocket_chat)
has a server, a client and a test that runs both.
