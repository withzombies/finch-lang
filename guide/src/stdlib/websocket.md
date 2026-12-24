# WebSockets

Use a WebSocket when either side can send the next message. A dashboard
might send one subscription request and receive many updates on the same
connection. For a single request and reply, start with [HTTP](tls-and-http.md).
Finch has a client and a server. For both ends of a chat room in one
package, run [`examples/websocket_chat`](https://github.com/withzombies/finch-lang/tree/main/examples/websocket_chat).

## Request an update

Open a client with `websocket.connect`. In this example the service expects
one text command, `subscribe birds`, and the caller wants the first reply.
The reply is a complete message, even if it crossed several network reads.

```finch
import time
import websocket

func firstUpdate(_ address: String) -> Result<websocket.Message, websocket.WebSocketError> {
    let options = websocket.Options(timeout: time.Duration.seconds(5), maxMessageBytes: 64 * 1024)
    let socket = websocket.connect(address, options: options)?
    return socket.use { channel in
        channel.send("subscribe birds")?
        return channel.receive()
    }
}
```

Pass the service's `wss://` URL to `firstUpdate`. Finch checks the server
certificate against the standard trust roots. A local test can use
`ws://127.0.0.1:8080/feed` for plain TCP. The client never follows a redirect
or retries with a different transport. To use a private certificate
authority, supply a [TLS configuration](tls-and-http.md)
in `options.tlsConfig`.

The block owns the conversation. On a return, including `.err`, `use` tries a
normal close and gives the caller the block's result. Cancellation closes
the socket without waiting for a reply. All aliases see the closed state.
Call `channel.close(code: 1000, reason: "done")?` inside the block if the
closing result matters. It waits at most one second for a reply.

## Read messages and handle a close

Text must be valid UTF-8 across the whole message. Use `send(bytes:)`
for binary data. `receive()` answers ping frames, skips pong frames and
reassembles fragments. If another task is sending, the pong follows its
message, and only the last ping gets one. `receive()` acknowledges a peer
close and delivers the close notice once. Later reads and writes return `.err(.closed)`.

```finch
import websocket

func summarize(_ message: websocket.Message) -> String {
    match message {
        case let .text(text) => text
        case let .binary(data) => f"{data.count} bytes"
        case let .closed(_, reason) => reason
    }
}

func main() {
    precondition(summarize(.text("こんにちは")) == "こんにちは")
    precondition(summarize(.binary([0, 255])) == "2 bytes")
    precondition(summarize(.closed(.some(1000), "done")) == "done")
}
```

The opening timeout covers TCP, TLS and the HTTP upgrade. Its default is
30 seconds. It stops counting once the connection is open. Use
[`tasks.withTimeout`](../api/tasks.md) on the operations that need a
deadline. A cancelled read may have consumed part of a frame. Finch
closes the connection, so open a fresh one before resubscribing.

```finch
import tasks
import time
import websocket

func nextUpdate(_ socket: websocket.Connection) -> Result<websocket.Message, TimeoutError<websocket.WebSocketError>> {
    tasks.withTimeout(time.Duration.seconds(2)) { socket.receive() }
}
```

## Agree on a protocol

Offer names in preference order. The server can select one or none.
Check `negotiatedProtocol()` before sending a message that requires a
particular format. Use ordinary HTTP headers to supply an origin or
authorization. Finch supplies the handshake fields and a fresh mask for
each outgoing frame.

```finch
import http
import websocket

func subscribe(_ url: String) -> Result<websocket.Message, websocket.WebSocketError> {
    let headers = http.Headers.empty().set("Origin", "https://birds.example")
    let options = websocket.Options(protocols: ["birds.v2"], headers: .some(headers))
    let socket = websocket.connect(url, options: options)?
    return socket.use { channel in
        guard let name = channel.negotiatedProtocol(), name == "birds.v2" else {
            return .err(.handshake("this feed requires birds.v2"))
        }
        channel.send(bytes: [1, 0])?
        return channel.receive()
    }
}
```

**Reject** a URL with a fragment or an invalid subprotocol before dialing.
A `#` fragment stays with the caller in HTTP. It has no place in a
WebSocket endpoint. A comma separates protocol names on the wire, so each
array entry must be a single token.

```finch
import websocket

func main() {
    let invalid = websocket.Options(protocols: ["birds.v1,birds.v2"])
    precondition(websocket.connect("wss://birds.example/feed#one").isErr)
    precondition(websocket.connect("wss://birds.example/feed", options: invalid).isErr)
}
```

## Accept connections on a server

Add an `upgrade` route to an [HTTP router](tls-and-http.md#serving-until-cancellation)
and answer it with `websocket.accept`. The other routes keep working on
the same port. The block owns the conversation, as `use` does for a client.

```finch
import http
import tasks
import websocket

func echo(_ channel: websocket.Connection) -> Result<Void, websocket.WebSocketError> {
    while case let .text(text) = channel.receive()? {
        channel.send(text)?
    }
    return .ok(())
}

func main() -> Result<Void, http.HttpError> {
    let router = http.Router.builder()
        .get("/health") { _ in http.Response.ok("ready") }
        .upgrade("/echo") { route in
            websocket.accept(route.request) { channel in echo(channel) }
        }
        .build()?
    let server = http.Server.bind("127.0.0.1:0", maxInFlight: 64)?
    let stop = tasks.Cancellation()
    par let serving = server.serve(router, until: stop)
    let reply = websocket.connect(f"ws://127.0.0.1:{server.localPort()}/echo").andThen { socket in
        socket.use { channel in
            channel.send("hello")?
            return channel.receive()
        }
    }
    stop.cancel()
    serving?
    precondition(reply.ok() == .some(.text("hello")))
    return .ok(())
}
```

`accept` checks the opening request before it calls the block. A plain
GET gets `426`. A malformed request gets `400` and a foreign origin `403`.
When the block returns `.ok`, the client sees close status 1000. After
`.err` it sees 1011. The error stays on the server, so log it inside the
block if you need it.

Each connection holds one of the server's `maxInFlight` slots until its
block returns. Allow for every client you expect to stay connected, plus
ordinary requests.

### Send from another task

A `Connection` belongs to the task that receives on it. Call `sender()`
for a `websocket.Sender` that any task can use. Messages from different
tasks go out whole, one after another. A chat room keeps one sender for
each member. A price feed keeps one for each subscriber.

```finch
import tasks
import time
import websocket

func broadcast(_ line: String, to members: [websocket.Sender]) {
    withScope { scope in
        for member in members {
            scope.spawn {
                _ = tasks.withTimeout(time.Duration.seconds(1)) { member.send(line) }
            }
        }
    }
}

func ticks(_ channel: websocket.Connection) -> Result<Void, websocket.WebSocketError> {
    let line = channel.sender()?
    withScope { scope in
        scope.spawn {
            while line.send("tick").isOk {
                tasks.sleep(time.Duration.seconds(1))
            }
        }
        // Reading answers pings and notices when the client leaves.
        while case .ok(.text(_)) = channel.receive() {}
        _ = line.requestClose()
    }
    return .ok(())
}
```

A peer that stops reading makes `send` wait. Put a timeout around the send,
as `broadcast` does, so one slow member cannot hold up the rest. If the
timeout interrupts a partly written message, that connection ends. Keep
sends outside an actor's turn: ask the actor for the current members,
then send to them.

Clients can do the same, over `ws://` and `wss://` alike. Once the
conversation has ended, `sender()` returns `.err(.closed)`.

**Reject** using the connection itself in a child task. `receive` and the
bytes it has buffered stay with the block that owns them.

```finch,compile_fail
import websocket

func invalid(_ channel: websocket.Connection) {
    withScope { scope in
        scope.spawn { _ = channel.send("tick") }
        _ = channel.receive()
    }
}
```

### Decide who can connect

A browser lets any page open a WebSocket to your server and attaches the
user's cookies. By default `accept` allows an `Origin` only when it names
the server's own host. List any other site that should connect. A client
that sends no `Origin`, such as a command line tool, is accepted, so check
credentials as well.

```finch
import http
import websocket

func feed(_ route: http.RoutedRequest) -> http.UpgradeReply {
    guard let key = route.request.headers.get("Authorization"), key == "Bearer birds" else {
        return .refused(http.Response.text(401, "sign in first"))
    }
    let options = websocket.AcceptOptions(
        protocols: ["birds.v2"], allowedOrigins: ["https://birds.example"], maxMessageBytes: 64 * 1024)
    return websocket.accept(route.request, options: options) { channel in
        channel.send("welcome")
    }
}

func main() -> Result<Void, http.HttpError> {
    let router = http.Router.builder().upgrade("/feed") { route in feed(route) }.build()?
    precondition(router.handle(http.Request.get("/feed")).status == 401)
    return .ok(())
}
```

To offer `wss://`, [give the server a certificate](tls-and-http.md#serving-https)
or put a proxy that terminates TLS in front of it. The origin check compares
the browser's `Origin` with the `Host` header, so a proxy must pass the public
host through. If it rewrites `Host`, add the public origin to `allowedOrigins`.

### Lost clients and shutdown

The server pings a quiet client every 30 seconds. If a pending `receive`
hears nothing for a whole interval after a ping, the connection ends. Set
`pingIntervalMs` to change the interval or to zero to turn pings off.
Pongs arrive through `receive`, so keep reading while you wait for work.

A client on a slow line gets more time. A ping waits behind the messages that you sent
before it, and the client cannot answer until it gets there. As long as messages are
waiting to be sent and the client's system takes some of them in each interval, the
connection stays. A client that never reads soon has full buffers, takes nothing more
and loses the connection.

The server cannot see how much of the data that has arrived the client's program has
read. That can be a few megabytes. If you stop sending and the client needs longer than one
interval for the rest, it can still be cut off. So can one that takes less than about
256 KiB in an interval, because systems confirm data in steps of up to that size.
Choose a longer interval for such clients.

When the server's stop signal fires, each client gets close status 1001.
The block sees `.closed` at its next `receive` and has the server's
`graceMs` to finish. Its task is cancelled after that.

## Limits

- Receive on one task. Control frames are serviced during reads and
  closing. A client has no background reader.
- The default limit is 8 MiB per message, counting all fragments together.
  An oversized send returns `.tooLarge` before writing. An oversized
  inbound message ends the conversation. Ping payloads can contain at most
  125 bytes, and a close reason can contain at most 123 UTF-8 bytes.
- This is [RFC 6455](https://www.rfc-editor.org/rfc/rfc6455) over HTTP/1.1.
  Compression extensions and WebSockets over HTTP/2 are outside this API.

See the [WebSocket reference](../api/websocket.md) for all options and
error cases.
