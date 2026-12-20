# WebSockets

Use a WebSocket when either side can send the next message. A dashboard
might send one subscription request and receive many updates on the same
connection. For a single request and reply, start with [HTTP](tls-and-http.md).

## Request an update

Open a client with `websocket.connect`. In this example the service expects
one text command, `subscribe birds`, and the caller wants the first reply.
The reply is a complete message, even if it crossed several network reads.

```finch
import websocket

func firstUpdate(_ address: String) -> Result<websocket.Message, websocket.WebSocketError> {
    let options = websocket.Options(timeoutMs: 5000, maxMessageBytes: 64 * 1024)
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
reassembles fragments. It acknowledges a peer close and delivers the
close notice once. Later reads and writes return `.err(.closed)`.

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
import websocket

func nextUpdate(_ socket: websocket.Connection) -> Result<websocket.Message, TimeoutError<websocket.WebSocketError>> {
    tasks.withTimeout(milliseconds: 2000) { socket.receive() }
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
        guard channel.negotiatedProtocol() == .some("birds.v2") else {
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

## Limits

- Keep the connection on one task. Control frames are serviced during
  reads and closing. There is no background reader.
- The default limit is 8 MiB per message, counting all fragments together.
  An oversized send returns `.tooLarge` before writing. An oversized
  inbound message ends the conversation. Ping payloads can contain at most
  125 bytes, and a close reason can contain at most 123 UTF-8 bytes.
- This is an [RFC 6455](https://www.rfc-editor.org/rfc/rfc6455) client over
  HTTP/1.1. Server upgrades, compression extensions and WebSockets over
  HTTP/2 are outside this API.

See the [WebSocket reference](../api/websocket.md) for all options and
error cases.
