# Pluggable Transports, TLS & HTTP (`io`, `tls`, `http`)

[API reference](../api/index.md) · [`tls`](../api/tls.md) · [`http`](../api/http.md)

You can test the first step of an HTTPS request without a network. Use
the URL’s host to start TLS. The session keeps the handshake state and
`clientHello` contains the bytes to send. This example sends those bytes
through an in-memory connection and stops before the server replies.

```finch
import http
import io
import tls

enum SetupError {
    case url(http.HttpError)
    case handshake(tls.TlsError)
}

func main() -> Result<Void, SetupError> {
    let request = http.Request.get("https://example.org/birds")
    let url = http.Url.parse(request.url).mapError { e in SetupError.url(e) }?
    let (session, clientHello) = tls.TlsSession.client(
        serverName: url.host,
        config: tls.TlsClientConfig.defaultWebpki()
    ).mapError { e in SetupError.handshake(e) }?

    let (client, server) = io.MemoryDuplexTransport.pair()
    precondition(!clientHello.isEmpty)
    precondition(client.writeAll(clientHello).isOk)
    precondition(server.readExact(clientHello.count) == .ok(clientHello))
    precondition(session.negotiatedVersion() == .unknown)
    return .ok(())
}
```

Finch separates **byte streams** (`io.ByteStream`, `io.StreamConnector`), **sans-IO TLS 1.3/1.2 encryption** (`tls`), and **composable HTTP/1.1, HTTP/2, and HTTP/3 clients and servers** (`http`), allowing transparent proxy chaining (SOCKS5, HTTP `CONNECT`) and mid-stream STARTTLS upgrades across any green-thread socket or in-memory test pipe.

---

## Pluggable Byte Transports & Proxies (`import io`)

Alongside [`io.Listener` and `io.Socket`](io.md) (which support binary `socket.writeBytes(_:)` and `file.writeBytes(_:)`), `import io` exports pluggable transport and proxy primitives:

| Type / Trait | Description |
| :--- | :--- |
| `ByteStream` | A link with `read`, `writeAll`, `finish` and `close`. `finish` [ends one direction](io.md#ending-one-direction). |
| `BufferedByteReader` | A reader with `readExact` and `readLine`. |
| `ByteTransport` | [Both together](io.md#links-and-lines). |
| `StreamConnector: Send` | Composable dialer trait (`associatedtype Transport: ByteTransport`, `connect(_ address: String)`). |
| `SocketTransport` / `MemoryDuplexTransport` / `RecordingTransport<Inner>` | Buffered `io.Socket` transport, `Send` in-memory duplex pipe (`pair()`), and traffic recorder. |
| `TcpConnector` / `Socks5Connector<Inner>` / `HttpConnectConnector<Inner>` | Direct TCP, RFC 1928/1929 SOCKS5 (IPv4, IPv6 or a domain, no-auth and username/password), and HTTP `CONNECT` tunnel connectors (freely nestable!). |
| `TcpSocks5Connector` / `TcpHttpConnectConnector` | Convenience aliases plus `socks5Connector(_:)`, `socks5Connector(_:username:password:)`, and `httpConnectConnector(_:)` factories over `TcpConnector`. |

```finch
import io

func makeMemoryPair() -> (io.MemoryDuplexTransport, io.MemoryDuplexTransport) {
    return io.MemoryDuplexTransport.pair()
}

func makeProxyConnector() -> io.TcpSocks5Connector {
    return io.socks5Connector("127.0.0.1:1080")
}
```

`SocketTransport.use` closes its underlying socket when the block ends.
With a `MemoryDuplexTransport` pair, leaving `use` or releasing the last
reference to one end lets the peer drain queued bytes before it reads EOF.
Keep both ends alive while you are still sending data.

### Reading a line without losing its bytes

The standard byte transports accept up to 1 MiB of text per line. A
longer line returns `.limitExceeded` and its bytes stay readable. A
newline can arrive in a different packet from the preceding text.
`readLine()` removes LF or CRLF and returns a final unterminated line
once. A lone CR at the end of the stream belongs to the text.

Use `io.recording` to see the original bytes, including the line ending.
Keep reading through the recorder so it can return any bytes it has
already fetched for the next call.

```finch
import io

func main() {
    let (sender, receiver) = io.MemoryDuplexTransport.pair()
    let input = io.recording(receiver)
    let message = "ready\r\nok".utf8.toArray()
    precondition(sender.writeAll(message).isOk)
    sender.close()

    precondition(input.readLine() == .ok("ready"))
    precondition(input.allBytesRead() == "ready\r\n".utf8.toArray())
    precondition(input.readExact(3) == .err(.closed))
    precondition(input.readLine() == .ok("ok"))
    precondition(input.allBytesRead() == message)
}
```

If `readExact` reaches EOF early, a smaller read can recover the prefix.
Bytes that arrive while a read is being cancelled, for example by
`tasks.withTimeout`, are also there for the next read. This holds for TCP,
TLS and in-memory connections. A read that has already returned its bytes
has delivered them. If the time limit ends the task before it uses them,
they are gone with its result. Where several tasks share a connection and
one of them can be cancelled, use `fill` to wait and `consume` to take a whole
message. Then the bytes leave the buffer only when you have used them.
An overlong line also leaves the bytes available. A line with invalid
UTF-8 is consumed and appears in the transcript even when decoding fails.
The write transcript records attempts. A failed write may have delivered
only a prefix to its destination.

To write a transport of your own, keep the extra bytes in an `io.ReadAhead`.
It has the same `read`, `readExact` and `readLine`, and takes a closure that
reads the link underneath. That closure should return as soon as it has bytes,
because a cancelled task can stop at a later loop, lock, wait or call.
The TCP, TLS, database and Redis links in this library use it too.

```finch
import io

let input = ["READY\r", "\nbody"].iter()
let held = io.ReadAhead.new()
let link: (Int) -> Result<[UInt8], io.IOError> = { _ in .ok((input.next() ?? "").utf8.toArray()) }
precondition(held.readLine(from: link) == .ok("READY"))
precondition(held.readExact(4, from: link) == .ok("body".utf8.toArray()))
```

---

## Sans-IO TLS 1.3 / 1.2 & STARTTLS (`import tls`)

`tls` wraps `rustls` behind a **sans-IO byte-pump engine** so TLS handshakes and encrypted records suspend cleanly on Finch green threads without blocking OS worker threads, and `TlsStream` implements `io.ByteTransport` for both immediate TLS and mid-stream STARTTLS upgrades.

| API | Description |
| :--- | :--- |
| `SelfSignedIdentity.generate(_ hostnames: [String])` | Generates an ephemeral self-signed PEM certificate + key for loopback testing. |
| `TlsClientConfig` | `.defaultWebpki()`, `.withRootCaPem(_:)`, `.withoutWebpkiRoots()`, `.withAlpn(_:)`, `.withClientIdentity(certPem:keyPem:)`, `.insecureSkipVerify()`. |
| `TlsServerConfig` | `.fromPem(certPem:keyPem:)`, `.fromIdentity(_:)`, `.withAlpn(_:)`. |
| `TlsConnector` / `TlsAcceptor` / `TlsStream` | Direct TLS connect/accept, `upgradeClient` / `acceptServer` / `upgradeTransportClient<T>` for STARTTLS, `.negotiatedVersion()`, `.negotiatedAlpn()`. |
| `tls.connect(_:port:)` / `tls.connectHttps(_:)` | One-liner TCP+TLS client helpers using Mozilla `webpki-roots` (`connectHttps` connects to port 443 with ALPN `["h2", "http/1.1"]`). |
| `TlsConnection` | Shareable client or server connection over any byte link, for pools and drivers. Its owner closes the link. |
| `SocketLink` | Shareable socket that may be encrypted, so one protocol implementation serves both. |
| `TlsWriter` | Shareable sending half from `stream.writer()`. Other tasks can write while one task reads. `nil` for a stream over custom callbacks. |
| `TlsSession` | Low-level sans-IO state machine (`feedCiphertext`, `writePlaintext`, `sendCloseNotify`, `info`). |
| `serverEndPointBinding()` | A hash of the server's certificate, on `TlsConnection`, `TlsStream` and `TlsSession`. See [below](#tie-a-login-to-the-connection). |

A local `TlsSession` releases its native state on final release. Use
`session.use` to release it at block exit, including an error or
cancellation. This low-level state machine never writes to a socket.

For an established `TlsStream`, `stream.use` attempts to send the TLS
close notification and closes the transport when the block returns,
including a returned error. Call `finish()` or `shutdown()` in the block if you need
to check the result of sending that notification. You can still read after it. Cancellation skips
network writes, releases the session and closes a directly wrapped
socket. Custom transport callbacks can suspend, so they run only on
ordinary exit. Give their backing resource its own lifetime. To discard a
failed stream immediately, `stream.abort()` performs the same cleanup
as cancellation, including closing a directly wrapped socket.

```finch
import tls

func main() -> Result<Void, tls.TlsError> {
    let (session, hello) = tls.TlsSession.client(
        serverName: "example.org", config: tls.TlsClientConfig.defaultWebpki()
    )?
    let version = session.use { live in live.negotiatedVersion() }
    precondition(!hello.isEmpty && version == .unknown)
    precondition(session.isClosed())
    return .ok(())
}
```

[Address selection](ip-and-dns.md) leaves the original host name intact
for TLS verification and HTTP authority. Pass unbracketed hosts to
`tls.connect`. The TCP endpoint adds IPv6 brackets, while the TLS name
excludes the brackets and interface zone. SOCKS5 sends domain names to
the proxy without local lookup and encodes numeric IPv6 in its IPv6
field. The native HTTP backend delegates name service to libcurl.

ALPN identifiers are opaque bytes. `TlsSessionInfo.alpnBytes` preserves
the negotiated identifier even if it contains invalid UTF-8. The display
helpers `alpn` and `negotiatedAlpn()` return `nil` for invalid text or
when no protocol was negotiated. Certificate data, private keys and
text lines use strict UTF-8 decoding with TLS-specific errors.

```finch
import tls

func buildClientConfig() -> tls.TlsClientConfig {
    return tls.TlsClientConfig.defaultWebpki().withAlpn(["h2", "http/1.1"])
}
```

### Tie a login to the connection

`serverEndPointBinding()` returns the channel binding `tls-server-end-point` of
[RFC 5929](https://www.rfc-editor.org/rfc/rfc5929#section-4), a hash of the server's certificate. Both ends of a
connection get the same bytes. Put them into what a login signs, and the login is worthless to somebody
in the middle who has another certificate, even one that the client trusts.

```finch
import io
import tls

func main() -> Result<Void, tls.TlsError> {
    let identity = tls.SelfSignedIdentity.generate(["db.example"])?
    let trust = tls.TlsClientConfig.defaultWebpki().withoutWebpkiRoots().withRootCaPem(identity.certPem)
    let (left, right) = io.MemoryDuplexTransport.pair()
    par let accepted = tls.TlsConnection.server(over: right, config: tls.TlsServerConfig.fromIdentity(identity))
    let client = tls.TlsConnection.client(over: left, serverName: "db.example", config: trust)?
    let server = accepted?
    precondition(client.serverEndPointBinding()? == server.serverEndPointBinding()?)
    return .ok(())
}
```

The signature of the certificate names the hash, and SHA-256 takes the place of MD5 and SHA-1. A certificate
with an Ed25519 signature has no binding, and the call returns an error. So does a call before the end of the
handshake. The binding does not replace the check of the certificate.

### An end and a cut are different

A peer ends its data with a closing alert, which is encrypted like the data. Anybody
on the path can end the TCP connection as well, but cannot make that alert. So a read
returns an empty array only after the alert. If the connection ends without it, the
read fails, and so does every later one. `wasCutOff()` tells this error from others.
What arrived before the cut is genuine and stays readable.

Some peers never send the alert. Ignore the error only if the data proves by itself
that it is complete, for example with a length at the start:

```finch
import io
import tls

func readRecord(link: tls.SocketLink, size: Int) -> Result<[UInt8], io.IOError> {
    var record: [UInt8] = []
    while record.count < size {
        let part = link.read(maxBytes: size - record.count)?
        if part.isEmpty { return .err(.closed) }
        record = record.appending(contentsOf: part)
    }
    // The record is complete, so nobody has to know how the connection ends.
    return .ok(record)
}
```

The [HTTP client](#a-reply-that-is-cut-off) follows this rule for you.

If a handshake or a later record fails, Finch sends the other side the reason as a TLS
alert before it returns the error. A server then logs `received fatal alert: UnknownCA`
for a client that does not trust its certificate. Finch waits at most a second for
the peer to take the alert.

---

## HTTP/1.1, HTTP/2 & HTTP/3 (`import http`)

For a long-lived conversation with messages in both directions, see
[WebSockets](websocket.md). For a custom HTTP/1.1 protocol switch,
`http.upgrade` returns the 101 response and any bytes already read from
the next protocol. Consume `pending` before reading from the transport.

For a small request, use `http.get` or `http.send`. For a file, use
[an upload or download](#sending-and-receiving-files). Build a client
when requests share a base URL, authorization or a retry policy. The
default client uses the host's libcurl for buffered requests. HTTP/2
and HTTP/3 availability depends on that build and the peer. The frame
codecs are separate from connection negotiation.

| API | Description |
| :--- | :--- |
| `Method`, `Url`, `Headers`, `Request`, `Response`, `HttpError` | Value-type HTTP primitives with case-insensitive headers and JSON helpers (`Response.json`, `Request.json`). |
| `HttpTransport: Send` | Pluggable transport trait implemented by `NativeHttpTransport` (`libcurl` HTTPS/H1.1/H2/H3), `GreenHttp1Transport` (pure-Finch H1.1 with chunked transfer, automatic `compress.gunzip`, redirects, SOCKS5 & HTTP `CONNECT` proxies), and `MockHttpTransport`. |
| `Client<T>` & top-level helpers | `defaultClient()`, `resilientClient(...)`, `bearerClient(token:...)`, `mockClient(...)`, `clientWithTransport`, `clientWithBaseUrl`, `get`, `postText`, `postJson`, `getJson`, `send`. |
| Client aliases & fluent builders | `NativeClient`, `ResilientClient`, `AuthenticatedClient`, `MockClient`, plus `.withBaseUrl`, `.withDefaultHeaders`, `.withDefaultHeader`, `.withDefaultHeader(_:from:)`, `.withUserAgent`, `.withBearerAuth`, `.withRetries`. |
| Server | `Router`, `HttpHandler`, `Intake`, `Answer`, [`BodyWriter`](#sending-a-reply-in-pieces), [`EventWriter`](#sending-events-as-they-happen), `Refusal`, `UpgradeReply`, `Server.bind(_:maxInFlight:)`, `serve(_:until:)`, `withServer` for the time of a block and the fixed-count helpers `serveOnce`, `serveN` and `serveConcurrent`. |
| Files as replies | [`Answer.file`](#sending-a-file) with ranges and `ETag`. |
| Streaming | `StreamingTransport`, `Client.withResponseBody`, `BodyReader` and `writeHttp1Body`. |
| Files | `uploadFile`, `MultipartForm`, `UploadRequest`, `UploadProgress`, `UploadTransport` and `download`. |
| Forms | [`MultipartReader`, `Part`](#reading-a-form-with-files) and `BodyReader.over` for a body in memory. |
| HTTP/2 & HTTP/3 Codecs | `H2Frame`, `h2DecodeFrame`, `hpackEncode`, `HpackDecoder`, `quicVarintEncode`/`Decode`, `H3Frame`, `qpackEncode`/`Decode`. |

```finch
import http

func buildRequest() -> http.Request {
    return http.Request.get("https://api.example.com/v1/health")
        .withHeader("Accept", "application/json")
}

struct Clients {
    let resilient: http.ResilientClient
    let authenticated: http.AuthenticatedClient
    let mock: http.MockClient
}

func buildClients(token: String) -> Clients {
    Clients(
        resilient: http.resilientClient(userAgent: "my-app/1.0"),
        authenticated: http.bearerClient(token: token),
        mock: http.mockClient([("/health", http.Response.ok("ok"))])
    )
}
```

### Hide a header from debug output

Printing a request or a response shows its headers, except the values of
`Authorization`, `Cookie`, `Proxy-Authorization` and `Set-Cookie`. No other
name is special. Mark the value of any other secret header with `mem.Secret`:

```finch
import http
import mem

func main() {
    let key = mem.Secret("k-52")
    let request = http.Request.get("https://api.example.com/birds").withHeader("X-API-Key", key)
    let field = request.headers.entries[0]
    precondition(f"{field!r}" == "HeaderField(name: \"X-API-Key\", value: [REDACTED])")
    precondition(request.headers.get("X-API-Key") == .some("k-52"))
}
```

`Headers.set` and `append`, `Request.withHeader` and `addingHeader`,
`Response.withHeader` and `Client.withDefaultHeader` all take a `String` or a
`mem.Secret<String>`. The server receives the same value. The mark stays with
the header when you copy the request, add other headers or follow a redirect.
Setting the header again with a plain `String` removes it. `headers.get`
returns a plain `String`, which prints like any other.

- To mark a header you received, set it again:
  `response.withHeader("X-Session", mem.Secret(value))`.
- Two headers with the same name and value are equal, marked or not. Read
  `field.isSecret` to see the mark.
- `hpackEncode` and `qpackEncode` send a marked field with the bit that forbids
  indexing it, and the decoders mark a field that arrives with it. The default
  client lets libcurl compress HTTP/2 headers, and libcurl has no such setting.
- A redirect to another origin does not receive a marked header. The request
  fails unless you decide otherwise. See
  [Secret headers and redirects](#secret-headers-and-redirects).

### A header that differs for each request

`client.withDefaultHeader(name, from:)` calls a closure for each request that
does not have the header. The closure runs in the task that sends, so it can
read a [task-scoped value](tasks.md#task-scoped-values). `nil` sends no
header. The closure may return a `String` or a `mem.Secret<String>`, such as
a token that expires.

```finch
import http
import trace

func main() {
    let (tracer, _) = trace.inMemoryTracer(serviceName: "shop")
    let mock = http.mockClient([("/stock", http.Response.ok("4"))])
    let client = mock.withDefaultHeader("traceparent", from: {
        tracer.currentContext().map { span in span.toTraceparent() }
    })
    tracer.withSpan(name: "checkout") { span in
        assert(client.get("https://shop.example/stock").isOk)
        let sent = mock.transport.asked()[0].headers.get("traceparent")
        assert(sent == .some(span.context.toTraceparent()))
    }
}
```

With `withRetries`, the order matters. `client.withDefaultHeader(...).withRetries()`
calls the closure again for each attempt.
`client.withRetries().withDefaultHeader(...)` calls it once and repeats the value.

### Limit the response before reading it

Use `withTimeout` to bound the wait and `withResponseLimit` to bound
the body. A response limit of zero permits an empty reply. An exact fit
succeeds. A timeout of zero, such as the rest of a budget that has run out,
returns `.timeout` and sends nothing. `withoutTimeout()` removes the limit.
A request also stops when its task is cancelled. While it waits for the
server it occupies no thread, so other tasks go on.

Requests reuse connections. Any task can use one that an earlier request to
the same host and port left open. A connection that nothing uses closes after
about 90 seconds, at most 102. A process runs at most one request at a time for every eight files
that it may open, and never more than 8192 on Linux or 128 on macOS, where the system's
libcurl [can use only the first 1024 descriptors](../files-and-networking.md#how-many-files-a-program-can-have-open).
A program raises its limit for open files when it starts, so these are the usual numbers.
A hard limit of 256 allows 32 requests at once, and one of 1024 allows 128.
Further requests wait for their turn, and that wait counts towards their time limit.
Check the status before decoding the payload.

```finch
import http
import time

func main() -> Result<Void, http.HttpError> {
    let client = http.mockClient([("/health", http.Response.ok("ready"))])
    let request = http.Request.get("https://api.example/health")
        .withTimeout(time.Duration.milliseconds(1500))
        .withResponseLimit(5)
    let response = client.send(request)?
    let checked = response.errorForStatus()?
    precondition(checked.text() == .ok("ready"))
    precondition(client.send(request.withResponseLimit(4)).isErr)
    return .ok(())
}
```

The native client stops accepting bytes at the limit. Buffered responses
have a default ceiling of 64 MiB. Finch's HTTP/1.1 client checks declared
lengths, chunked replies and bodies that end when the connection closes.
It also limits the total decoded bytes across all gzip members. The
green HTTP/1.1 transport accepts identity and gzip (including `x-gzip`).
When it unpacks a body, it removes `Content-Encoding` and `Content-Length` from the
reply, because they describe the packed bytes. A gateway can pass the reply on as it is.
Both buffered and streaming reads reject unsupported or stacked content
encodings. A custom transport should
check the limit as it reads. `Client.send` checks the returned body too.
With [streaming](#reading-a-response-in-chunks), a read that crosses the
limit fails with `IOError.limitExceeded`. You can still stop reading early.

### A reply that is cut off

A `Content-Length` or chunks show whether a body is complete. If it is not, you get an
error, over HTTP and HTTPS. If it is, the client does not care how the connection ends.

An old server may send neither and mark the end of the body by closing the
connection. Over HTTPS the client then expects the
[closing alert](#an-end-and-a-cut-are-different) and returns an error without it. If you have
to read from a server that never sends the alert, say so for that client:

```finch
import http

func oldPrinterClient() -> http.Client<http.GreenHttp1Transport> {
    http.clientWithTransport(http.GreenHttp1Transport.direct().acceptingCutOffReplies())
}
```

Such a reply can be too short without an error. Bodies with a length or chunks are still
checked. Without TLS nobody can tell a cut from an end.

### Header values that are not UTF-8

A header value is a `String`. Text in UTF-8 arrives as it was sent, in every version of
HTTP. Some old programs send other bytes, such as `caf\xE9` in Latin-1. Each part of such a
value that cannot be read becomes `\u{FFFD}`. Finch does not guess the encoding.
`headers.getBytes(name)` gives the exact bytes.

```finch
import http

func main() {
    let headers = http.Headers.of([("X-Name", "café")])
    precondition(headers.get("x-name") == .some("café"))
    precondition(headers.getBytes("x-name") == .some([99, 97, 102, 0xC3, 0xA9]))
}
```

- **Two different values can have the same text.** `caf\xE9` and `caf\xE8` are both
  `caf\u{FFFD}`. Compare the bytes if something depends on the value, such as a key of your
  own. Two `HeaderField` values are equal only if their bytes are.
- **Pass a field on, not its text.** A proxy that copies the fields of `headers.entries`
  sends the bytes that it got. `headers.set(name, text)` sends the text, with `\u{FFFD}`.
- **Reject** a damaged value in a header that decides something. The whole message is then
  an error, and a server answers `400`. This holds for the length and the framing, `Host`,
  `Connection`, `Upgrade`, `Location`, `Origin`, `Range`, `ETag`, `Cache-Control`, `Vary`,
  logins, cookies, the type and the encoding of the body, `Forwarded`, and names that begin
  with `If-`, `Proxy-`, `Sec-`, `Access-Control-` or `X-Forwarded-`.

A name is always ASCII. A value with a control character other than a tab is an error in every
version of HTTP. With a line break in it, a proxy would write two headers where one arrived.
In HTTP/2 and HTTP/3, a blank at an end of a value, a capital in a name and any blank in a
pseudo-header such as `:path` are errors too. `Headers.validate` checks what your program
sends, and both clients and the server call it. `hpackEncode` and `qpackEncode` do not. If a reply has
more headers than the client keeps, you get an error too. No header is left out without one.

### A server that answers early

A server may refuse a request before it has the whole body, for example with `401` or
`413`. `uploadFile`, `upload` and `GreenHttp1Transport` read while they send. After a status of 300
or more they stop sending and return the reply. After a 2xx status they send the rest.

### Private certificates

The default client trusts the system's certificate authorities. For a private
authority, or a server that asks for a client certificate, give
`GreenHttp1Transport` your own TLS settings.

```finch
import http
import tls

func internalClient(companyCa: String, certPem: String, keyPem: String) -> http.Client<http.GreenHttp1Transport> {
    let trust = tls.TlsClientConfig.defaultWebpki()
        .withRootCaPem(companyCa)
        .withClientIdentity(certPem: certPem, keyPem: keyPem)
    return http.clientWithTransport(http.GreenHttp1Transport.direct().withTlsConfig(trust))
}
```

A redirect to another origin does not receive the client certificate.

### Sending and receiving files

If the server expects the contents of one file as the whole body, use
`uploadFile`. It sends a `PUT`. The return value includes the HTTP
status. Call `errorForStatus()` when a non-success response should
stop the operation.

```finch
import http

func putReport(_ path: String, to url: String) -> Result<http.Response, http.HttpError> {
    let response = http.uploadFile(path, to: url, contentType: "text/csv")?
    return response.errorForStatus()
}
```

For a form, give each part its field name. `file` reads a regular file
when the request is sent. `bytes` accepts data already in memory.
Repeated names preserve order, so the server receives two photos here.
Finch sends the final path component unless you supply `filename:`.

```finch
import http
import time

func postPhotos(_ path: String, token: String) -> Result<http.Response, http.HttpError> {
    let form = http.MultipartForm.empty()
        .field("title", "Chaffinch")
        .file("photo", path: path, contentType: "image/jpeg")
        .bytes("photo", [0, 255], filename: "preview.bin")
    let request = http.Request.post("https://birds.example/photos")
        .withTimeout(time.Duration.seconds(30))
        .withResponseLimit(1_048_576)
        .withMultipart(form)
    let client = http.defaultClient().withBearerAuth(token)
    let response = client.upload(request) { progress in
        print(f"{progress.sent} of {progress.total} bytes")
    }?
    return response.errorForStatus()
}
```

Progress includes the form headers and boundaries. The first update
reports zero bytes. The last write can succeed even if the server
later refuses the upload. If it [refuses early](#a-server-that-answers-early), the updates
stop before the total. Check the response. Keep the file unchanged
until the call returns. Finch detects a file that grows or shrinks,
but cannot detect an edit that preserves its length.

`withFile` and `withMultipart` finish a `PUT`, `POST` or `PATCH` request.
Use `upload` to send it. The writer streams file contents over HTTP/1.1
or HTTPS and closes the file itself. An upload runs once, even with
retry middleware. A redirect returns the response to you. Decide if
the new address should receive the file before sending it again.
**Reject** adding your own body, `Content-Length`, `Content-Type` or
`Transfer-Encoding`. The writer owns those fields and the boundary.
Forcing HTTP/2 or HTTP/3 is unsupported for streamed uploads.

This test sends a form through the mock without contacting a server.
The mock records up to 16 MiB including framing.

```finch
import http

func main() -> Result<Void, http.HttpError> {
    let mock = http.MockHttpTransport.create()
    mock.always(.post, "/photos", .respond(http.Response.statusOnly(201)))
    let client = http.clientWithBaseUrl("https://birds.example", transport: mock)
    let form = http.MultipartForm.empty().bytes("photo", [0, 255], filename: "wing.bin")
    let reply = client.upload(http.Request.post("/photos").withMultipart(form))?
    let sent = mock.asked()[0]
    precondition(sent.headers.contentLength() == .some(sent.body.count))
    precondition(reply.status == 201)
    return .ok(())
}
```

To save a complete response, `http.download(url, to: path)` returns
the byte count. The client version lets you set a maximum decoded size.
Finch stages the write beside the destination and replaces it only
after a successful, complete transfer. An HTTP error, a partial
response or a read past the limit leaves the previous file in place.

```finch
import http

func saveReport(_ url: String, to path: String) -> Result<Int, http.HttpError> {
    let request = http.Request.get(url).withResponseLimit(8 * 1024 * 1024)
    let client = http.clientWithTransport(http.GreenHttp1Transport.direct())
    return client.download(request, to: path)
}
```

### Reading a form with files

A browser sends a form with files as `multipart/form-data`. `MultipartReader`
reads it one part after the other. `next` gives a `Part`, or `nil` after the
last one. A part is a [byte source](io.md#copying-bytes-with-a-limit), so a
large file never has to fit in memory. The reader itself keeps one piece of
16 KiB, one boundary and the headers of one part.

This handler saves each photo and prints its title. It also shows how to test
a handler without a socket.

```finch
import crypto
import fs
import http
import io
import tempfile

func savePhotos(_ request: http.Request, in directory: String) -> Result<Int, IOError> {
    let body = http.BodyReader.over(request.body)
    let form = http.MultipartReader.over(body, for: request)?
    var saved = 0
    while let part = form.next()? {
        if part.name == "title" { print(part.text(atMost: 1_000)?) }
        guard part.name == "photo" else { continue }
        let name = crypto.randomHex(16).mapError { e in IOError.other(e.description()) }?
        let count = io.withWriter(f"{directory}/{name}", mode: .atomicReplace) { file in
            io.pumpBytes(from: part, to: file)
        }?
        print(f"{part.givenName ?? "no name"}: {count} bytes")
        saved += 1
    }
    return .ok(saved)
}

func main() -> Result<Void, IOError> {
    let text = [
        "--wing", "Content-Disposition: form-data; name=\"title\"", "", "Chaffinch",
        "--wing", "Content-Disposition: form-data; name=\"photo\"; filename=\"../nest.jpg\"",
        "Content-Type: image/jpeg", "", "not really a photo", "--wing--", ""
    ].join("\r\n")
    let request = http.Request.post("/photos").withText(text)
        .withHeader("Content-Type", "multipart/form-data; boundary=wing")
    let saved: Result<Int, fs.FsError> = tempfile.withTempDir { directory in
        savePhotos(request, in: directory.path()).mapError { e in fs.FsError.io(e.description()) }
    }
    precondition(saved == .ok(1))
    return .ok(())
}
```

It prints `Chaffinch` and `../nest.jpg: 18 bytes`.

**Never use `givenName` as a path.** It comes from the client, exactly as it was
sent. A name such as `../nest.jpg` would leave the directory, and two visitors
can send the same name. Choose your own name, as above, and keep the given one
only as text to show. `givenType` is a claim too. It is `nil` if the client sent
none, and `givenName` is `nil` for a plain field. If nobody chose a file, the
browser sends an empty part with an empty `givenName`.

Each part ends when you call `next` again. Bytes that you did not read are
skipped, and the old part returns `.err(.closed)`. It never reads from the next
part. `next` returns `nil` only after it has read the body to its end. **Do not act
on a form before that**, because a client that leaves halfway is an error of a
later call.

| Limit | What happens above it |
| :--- | :--- |
| `over(maxParts: 100)` | The form fails |
| `over(maxHeaderBytes: 8_192)`, for the headers of each part and for text before the first boundary | The form fails |
| `part.text(atMost:)` and `part.bytes(atMost:)`, without a default | The form fails with `.limitExceeded` |
| The size of the whole form | The limit of the body: `atMost` of the route, or `maxBodyBytes` of the server |

A form that fails stays failed. Every later `next` and `read`, also of the body,
gives the same error. These are errors too: a missing last boundary, a line that
ends without CR, a header line that continues the one before, a part without a
name, two `Content-Disposition` headers, a transfer encoding such as `base64`, a
name or text field that is not UTF-8, and a line in the data that begins with the
whole boundary. A quote in a file name arrives as `%22`, as browsers write it.

The example takes a form from `request.body`, which is in memory already. For
large files, use a [`receive` route](#reading-a-request-body-as-it-arrives). It
lends you the `body` to pass to `over`, and memory stays small. If the form is
broken or too large, pass the error on, and the client gets `400` or `413`.

**Reject** reading one form from two tasks. The body has one position. To use more
cores, read pieces in one task and give *them* to others.

```finch,compile_fail
import http

func invalid(_ request: http.Request) -> Result<Void, IOError> {
    let form = http.MultipartReader.over(http.BodyReader.over(request.body), for: request)?
    withScope { scope in
        scope.spawn { _ = form.next() }
        scope.spawn { _ = form.next() }
    }
    return .ok(())
}
```

### When a request can run twice

`withRetries` can repeat a buffered `GET`, `HEAD`, `PUT`, `DELETE` or
`OPTIONS` after a transport failure, timeout, 429 or 5xx. The attempt
count includes the first send. A `Retry-After` delay in seconds sets
a minimum wait. A date, conflicting values or an invalid delay returns
the response for the caller to handle. A positive request timeout covers
the entire operation, including waits. A streaming response can retry
only before its reader reaches the callback.

An unanswered `POST` or `PATCH` may already have changed the server.
Retry middleware sends it once. The server can also reply with a
redirect. Use `followingRedirects(false)` to inspect that reply yourself.

### How redirects change a request

For a buffered request, Finch resolves the `Location` against the current
URL and uses the following rules at **each** hop.

| Status | Next request |
| --- | --- |
| 301, 302 | Change `POST` to `GET`. Keep other methods. |
| 303 | Use `GET` unless the request was `HEAD`, which stays `HEAD`. |
| 307, 308 | Keep the current method and body. |

For example, after a `PUT` receives a 303, Finch fetches the result
with a `GET`. It drops the upload and its headers, including the length,
type, language and digest. If that `GET` receives a 307, the next request
is still a `GET`. The upload stays on the first request.

Changing the scheme, host or effective port changes the origin. Finch
removes authorization and cookie headers on an origin change. It returns
the redirect response if following it would forward a nonempty body to
a different origin or switch from HTTPS to plain HTTP. Streaming uploads
always return the redirect to the caller. Other headers go along, except
those that you [marked as secret](#secret-headers-and-redirects).

### Secret headers and redirects

A header set with a `mem.Secret` stays on its origin. If a redirect leads to
another one, the request fails with `HttpError.secretHeaderRedirect`, and Finch
sends nothing there. The error has the name of the header and the scheme, host
and port of the other origin. It never has the value, or the rest of the address.

```text
http redirect not followed: it leads to https://files.example, and the header X-API-Key is marked as secret. Nothing was sent there. Use followingRedirects(secretHeaders: .leaveOut) to go on without the header, or .sendAlong to send it to other origins
```

If you expect such a redirect, say in the request what happens to its secret
headers. An API that needs the key may redirect to a file store that does not:

```finch
import http
import mem

func fetchPhoto(_ url: String, key: mem.Secret<String>) -> Result<http.Response, http.HttpError> {
    let request = http.Request.get(url)
        .withHeader("X-API-Key", key)
        .followingRedirects(secretHeaders: .leaveOut)
    return http.send(request)
}

func explain(_ error: http.HttpError) -> String {
    match error {
        case let .secretHeaderRedirect(header, origin) => f"{header} was not sent to {origin}"
        case _ => error.description()
    }
}
```

| `secretHeaders:` | A redirect to another origin |
| --- | --- |
| `.refuse`, the default | Fails with `.secretHeaderRedirect`. |
| `.leaveOut` | Is followed without the secret headers. |
| `.sendAlong` | Is followed with them. Every origin on the way receives them. |

- The choice covers the whole request, including headers that a client adds
  with `withDefaultHeader`. To choose for each header, use
  `followingRedirects(false)` and build the next request yourself.
- A header that was left out stays out, also when a later redirect returns to
  the first origin.
- `Authorization`, `Proxy-Authorization` and `Cookie` never go to another
  origin, whatever you choose. Dropping them is not an error, marked or not.
- The error comes before the other rules. A `POST` with a secret header and a
  307 to another origin fails. With `.leaveOut` or `.sendAlong` you get the
  redirect response, because its body does not go along either.
- Retry middleware does not repeat a refused redirect.

### Routing without opening a socket

Build the route table once. A `RoutedRequest` exposes both the original
request and any named parameters. Here a literal segment wins over a
parameter. Splitting the path before decoding it lets one parameter
contain a slash.

```finch
import http

func main() -> Result<Void, http.HttpError> {
    let router = http.Router.builder()
        .get("/users/{id}") { r in
            http.Response.ok(r.pathParam("id") ?? "")
        }
        .get("/users/me") { _ in http.Response.ok("profile") }
        .build()?
    let reply = router.handle(http.Request.get("/users/a%2Fb?full=yes"))
    precondition(reply.text().ok() == .some("a/b"))
    let me = router.handle(http.Request.get("/users/me"))
    precondition(me.text().ok() == .some("profile"))
    let other = router.handle(http.Request.post("/users/me"))
    precondition(other.status == 405)
    precondition(other.headers.get("Allow") == .some("GET"))
    return .ok(())
}
```

Every parameter consumes one nonempty segment. Decoding happens once
and preserves the original URL in `r.request.url`. Malformed escapes or
invalid UTF-8 give `400`. An unknown path gives `404`. A known path with
a different method gives `405` and an `Allow` header. The builder supports
`get`, `head`, `post`, `put`, `patch`, `delete`, `options` and `route`.

**Reject** two GET patterns `/users/{id}` and `/users/{name}` at
`build()`. These have the same path shape. The error
`.invalidRoute(first, second)` names both. Invalid syntax gives the
same pattern twice.

Route handlers may run concurrently. Share an actor, immutable values
or a pool, and open any task-local resource inside the handler.
**Reject** a captured file even if a helper forwards the closure.

```finch,compile_fail
import http
import io

func invalid(_ file: io.File) {
    let _ = http.Router.builder().get("/") { _ in
        let _ = file.readLine()
        return http.Response.ok("ok")
    }
}
```

### Headers that are not valid

A line break in a header would end it early. If part of a value comes from a
visitor, for example in a `Location`, that visitor could add headers and a body
of their own. So the server never sends such a reply. The client gets `500`, and
the server writes one line to standard error. The line names the header and
leaves out its value:

```text
http: a reply was refused: http protocol error: invalid value for HTTP header Location
```

A name must be a token, such as `X-Tag`. A value must not contain control characters
other than a tab. Encode text from outside before you put it in an address, for example with
[`uri.percentEncode`](uri.md). `writeHttp1Response` and `writeHttp1Body` return the
error and write nothing. `serveOnce` sends the `500` and returns the error too.

### A body limit for one route

A handler gets the complete body. `atMost:` limits it for one route, in
bytes. The limit can be lower or higher than the `maxBodyBytes` of the
server, which applies to every other route. A larger body gets `413`, and
the handler does not run. If the client announces the size, the server
refuses before it reads any of the body.

```finch
import http

func main() -> Result<Void, http.HttpError> {
    let router = http.Router.builder()
        .post("/notes", atMost: 65_536) { route in
            http.Response.ok(f"{route.request.body.count} bytes")
        }
        .build()?
    precondition(router.handle(http.Request.post("/notes").withText("wren")).text().ok() == .some("4 bytes"))
    return .ok(())
}
```

`router.handle` calls the route directly, so no limit applies there. The
server checks it.

### Reading a request body as it arrives

A large upload should not have to fit in memory. `receive` runs your block
when the headers have arrived, and lends it the body as a `BodyReader`.
The client can send only as fast as you read, so the memory stays the same
for every size.

```finch
import http
import io
import time

func backups(_ isAdmin: ((http.Request) -> Bool) & Send) -> Result<http.Router, http.HttpError> {
    http.Router.builder()
        .receive(.put, "/backup", atMost: 2_000_000_000, within: time.Duration.hours(1)) { route, body in
            guard isAdmin(route.request) else { return .ok(http.Answer.text(403, "not yours")) }
            let size = io.withWriter("backup.bin", mode: .atomicReplace) { file in
                io.pumpBytes(from: body, to: file)
            }?
            return .ok(http.Answer.text(201, f"{size} bytes"))
        }
        .build()
}
```

You must give both limits. `atMost` counts the bytes of the body. `within`
is the whole time from the headers to the end of the body.
[`bodyTimeout`](#clients-that-send-slowly) applies too, but only while a
read waits. A slow database is not the client's fault.

Your block runs even if the announced size is above `atMost`. So a stranger
gets the `403`, and only an administrator learns about the limit. Do not
do expensive work before the first read.

If a read fails, pass the error on with `?`. The file above is then not
replaced, and the server chooses the answer:

| What happened to the body | `body.failure` | The client gets |
| --- | --- | --- |
| More than `atMost` bytes, with or without an announced size | `.tooLarge` | `413` |
| `within` is over, or the client is too slow | `.tooSlow` | `408` |
| The framing is broken, or a `MultipartReader` refused the form | `.malformed` | `400` |
| The client closed the connection | `.clientLeft` | Nothing |
| Nothing. The error came from your block | `nil` | `500` without details |

If the block returns `.ok`, that answer is sent, whatever happened to the
body. **Do not act on a body before you have read its end.** The first
failure stays, so each later read fails as well.

To read a form with files, give `body` and `route.request` to
[`MultipartReader.over`](#reading-a-form-with-files).

The body belongs to the block. **Reject** keeping the reader, or reading
from another task. To use more cores, read pieces in the block and give
those to other tasks.

```finch,compile_fail
import http
import time

func invalid() {
    let _ = http.Router.builder()
        .receive(.put, "/backup", atMost: 100, within: time.Duration.seconds(5)) { _, body in
            withScope { scope in
                scope.spawn { _ = body.read(16_384) }
            }
            return .ok(http.Answer.text(200, "done"))
        }
}
```

### Sending a reply in pieces

A large export should not have to fit in memory either. A route added with
`answer` returns an `Answer`, and `Answer.stream` makes one whose body your
block writes:

```finch
import http

func reports() -> Result<http.Router, http.HttpError> {
    http.Router.builder()
        .answer(.get, "/report.csv") { route in
            http.Answer.stream(contentType: "text/csv") { out in
                for row in 0..<1_000_000 { out.writeAll(f"{row},wren\n".utf8.toArray())? }
                return .ok(())
            }
        }
        .build()
}
```

`out` is a `BodyWriter`. It collects about 16 KiB and then sends them, so
small writes cost little. `out.flush()` sends at once. A write waits while
the client is not ready, so the memory stays the same for every size, and
[`writeTimeout`](#clients-that-read-slowly) applies to each piece.

If you know the size, pass `length:`, and a browser can show progress. You
must then write exactly that many bytes. For another status, use
`copy(status:)`. The request body has been read before your handler runs.
`answer` takes `atMost:` for [its limit](#a-body-limit-for-one-route), and a
`receive` block can return a stream too.

**Pass on every error with `?`.** The status goes out with the first piece,
and it cannot be taken back. So the time of a failure decides:

| When the block fails | The client gets |
| --- | --- |
| Before the first piece or `flush` | `500` through `refused` |
| Later | A reply that breaks off, so it knows that the body is not complete |

A wrong `length` counts as a failure, even if the block returns `.ok`. The
server does not report the error anywhere, so log it in the block.

When the client leaves, the next write fails and your block ends through
`?`. A block that only computes or waits goes on until it writes. When the
server stops, it cancels blocks that still run after `grace`. Put
cleanup into `scoped` or a `Drop`, which run in each case.

A `HEAD` request needs a route of its own, `answer(.head, ...)`, as every
method does. The client gets only the headers, and the block does not run. The
statuses 204 and 304 cannot have a body, so a stream with one of them becomes
a `500`. Use `Answer.from(http.Response.statusOnly(204))` there.

An HTTP/1.0 client gets a body without `length` that ends when the
connection closes. If the block fails, the server resets the connection, since
nothing else tells such a client that the end is missing. macOS can lose the
reset if the client is behind. The client then waits until its own time limit.
Pass `length:` if you serve such clients.

The writer belongs to the block. After the block each write returns
`.closed`. **Reject** writing from another task, because the bytes have one
order. Prepare the parts in several tasks and write them in the block.

```finch,compile_fail
import http

func invalid() {
    let _ = http.Answer.stream(contentType: "text/plain") { out in
        withScope { scope in
            scope.spawn { _ = out.writeAll([97]) }
        }
        return .ok(())
    }
}
```

### Sending a file

`Answer.file` sends an open file, one piece at a time:

```finch
import http
import io

func films(_ folder: String) -> Result<http.Router, http.HttpError> {
    http.Router.builder()
        .answer(.get, "/films/{id}") { route in
            guard let name = known(route.pathParam("id") ?? "") else { return http.Answer.text(404, "no such film") }
            guard case let .ok(film) = io.File.openReadOnly(f"{folder}/{name}") else {
                return http.Answer.text(404, "no such film")
            }
            return http.Answer.file(film, for: route.request, contentType: "video/mp4", etag: "v7")
        }
        .build()
}

func known(_ id: String) -> String? { if id == "wren" { .some("wren.mp4") } else { nil } }
```

This opens the film for each request. If many clients ask for the same file, open
it once as an [`io.SharedFile`](io.md#iosharedfile). Every reply reads at its own position:

```finch
import http
import io

func oneFilm(_ film: io.SharedFile) -> Result<http.Router, http.HttpError> {
    http.Router.builder()
        .answer(.get, "/film") { route in
            http.Answer.file(film, for: route.request, contentType: "video/mp4", etag: "v7")
        }
        .build()
}
```

For bytes that the program has already, such as a file that
[it carries](../modules-and-workspaces.md#files-in-the-program), use `io.MemoryFile(bytes: data)`. It answers
the same requests, ranges included.

With a `SharedFile` the server keeps sending the file that it opened, also when a new version gets
the same name. That fits a version in `etag:` that does not change.

**You open the file, so you decide which paths exist.** If the name comes from
the request, open it with `openFile` of an [`fs.Root`](fs-and-process.md#writing-below-a-directory),
which never leaves its folder. Never join it to a path yourself. The content type is not guessed.

The client can ask for one part with `Range`, to move a film forward or to go on
with a download. `for:` takes the request, so that the answer can fit it:

| The client sends | It gets |
| --- | --- |
| No `Range`, or one that is not valid | `200` with the whole file |
| One range, such as `bytes=500-999`, `bytes=500-` or `bytes=-500` | `206` with that part |
| One range that begins after the end | `416` with the size |
| Several ranges | `200` with the whole file |
| `If-None-Match` with the version it has | `304` without a body |
| `If-Range` with another version, a weak one or a date | `200` with the whole file |
| `HEAD` | The headers of the whole file |

`etag:` is the version of the contents, for example a hash or a number that
changes with every change. Give the plain text, and the server adds the
quotes. **The same version must mean the same bytes**, or a client joins parts of
two files. Without a version leave `etag:` out. Then the client gets a part only
if it does not send `If-Range`.

The file closes when the reply ends, breaks off or is cancelled, unless your
program keeps it. If it is already closed or is not a regular file, or
`etag:` contains a space or a quote, the client gets `500`.

The size is read once, before the status goes out. If the file grows while it is
sent, the client gets the part that was promised. If it shrinks, the reply
breaks off. A file that is overwritten in place can still mix old and new bytes.
Write a new file with `mode: .atomicReplace`, which does not touch the open one.

Do not compress such an answer in a wrapper, because the ranges count the bytes of
the file. Use `answer(.head, ...)` as well if clients ask for the size first.

### Sending events as they happen

`Answer.events` keeps the connection open and sends *server-sent events*. A
page reads them with `new EventSource("/sightings")`. Use it when only the
server has news. For both directions, use a WebSocket.

```finch
import http
import tasks
import time

func sightings(_ next: ((String) -> (String, String)?) & Send) -> Result<http.Router, http.HttpError> {
    http.Router.builder()
        .answer(.get, "/sightings") { route in
            var last = route.request.headers.get("last-event-id") ?? ""
            return http.Answer.events { events in
                while true {
                    if let (id, bird) = next(last) {
                        events.send(bird, event: "sighting", id: id)?
                        last = id
                    } else {
                        tasks.sleep(time.Duration.seconds(1))
                    }
                }
                return .ok(())
            }
        }
        .build()
}
```

Each `send` leaves at once. Line breaks in the text arrive as `"\n"`. The
page listens for the name in `event:`, or for `"message"` without one.

A browser connects again by itself when the stream ends or breaks. It then
sends the last `id` as `Last-Event-ID`, so you can go on from there.
`events.retry(after:)` sets how long it waits before that.

**Reject** a line break in `event` or `id`, and a zero character in `id`. Such a
`send` returns an error and sends nothing. Otherwise a name from a user could
add events of its own.

The headers go out before your block runs. So check what can fail first, and
return another answer, such as `Answer.text(404, ...)`. A browser does not
connect again after an error status.

An open stream holds a place, so `maxInFlight` must be larger than the
number of viewers. The place is free again in these cases:

| What happens | When the server ends the stream |
| --- | --- |
| The client closes the connection | At once, also while the stream is silent |
| The client does not read | After [`writeTimeout`](#clients-that-read-slowly) for a piece. Until then `send` waits, so the memory stays the same. |
| The client vanishes without closing, for example without a network | When the operating system gives up on a comment or an event. On Linux that takes about 15 minutes by default. |
| The server begins to stop | At once. It does not wait for `grace`. |

The server cancels your block for the first and the last case, and when a comment
cannot be sent. The block ends at its next wait. Only exit actions run then, such
as `scoped` or a `Drop`. A block that never waits goes on.

After 15 seconds of silence the server sends a comment, which browsers
ignore. It finds clients that vanished and keeps proxies from closing the
connection. A stream with a `Content-Encoding` gets no comments, because they
would damage it. Do not compress events. A wrapper must keep the answer with
`copy` or `withHeader`. If it builds a new `Answer`, nobody watches the
client. A time limit around the reply also ends the stream.

A client that closes only its sending side counts as gone.

### Deciding before the body arrives

A `Router` is an `HttpHandler`. The server calls `begin` on a handler when
the headers have arrived. `request.body` is empty at this point, and
`request.bodyUnread` is true if a body follows. `begin` returns an
`Intake`, which says what to do with it:

| `Intake` | What the server does |
| --- | --- |
| `.answer(answer)` | Sends the answer. Nobody reads the body. |
| `.collect(atMost:, block)` | Reads the whole body, then calls the block with the complete request. `nil` means the limit of the server. |
| `.receive(atMost:, within:, block)` | Calls the block at once with a `BodyReader`. |

Each way ends in an `Answer`, which has a status, headers and a body. Make
one with `Answer.text` or `Answer.from(response)`. `answer.whole()` gives
the `Response` back, which you can keep or compare. It gives `nil` for a
[reply in pieces](#sending-a-reply-in-pieces).

The default `begin` collects the body and calls `handle`, so a handler that
only has `handle` works as before.

The server calls `refused` when it refuses a request by itself, such as a
body that is too large or headers that it cannot read. Use it to add a
request id, to send your own error page or to write a line in a log.
`refusal.request` is `nil` if the headers were incomplete or invalid. A
client that left gets no answer, so there is no call either. `refused` has
five seconds. After that, or without your own `refused`, the client gets a
short text such as `413 Content Too Large`.

#### Wrapping a handler

A handler around another one must pass on all four methods. If it forgets
`begin`, `receive` and `answer` routes give `501`. To do something with the answer,
wrap the blocks too, because they run after `begin` has returned.

```finch
import http

struct Tagged { let inner: http.Router }

func tag(_ answer: http.Answer) -> http.Answer { answer.withHeader("X-Service", "birds") }

impl http.HttpHandler for Tagged {
    func handle(_ request: http.Request) -> http.Response { self.inner.handle(request) }
    func upgrade(_ request: http.Request) -> http.UpgradeReply? { self.inner.upgrade(request) }
    func refused(_ refusal: http.Refusal) -> http.Answer { tag(self.inner.refused(refusal)) }
    func begin(_ request: http.Request) -> http.Intake {
        match self.inner.begin(request) {
            case let .answer(answer) => .answer(tag(answer))
            case let .collect(atMost, run) => .collect(atMost: atMost, { whole in tag(run(whole)) })
            case let .receive(atMost, within, run) => .receive(atMost: atMost, within: within, { body in
                .ok(tag(run(body)?))
            })
        }
    }
}

func main() -> Result<Void, http.HttpError> {
    let router = http.Router.builder().get("/health") { _ in http.Response.ok("ready") }.build()?
    let intake = Tagged(inner: router).begin(http.Request.get("/health"))
    guard case let .collect(_, run) = intake else { return .err(.protocolError("expected collect")) }
    precondition(run(http.Request.get("/health")).headers.get("x-service") == .some("birds"))
    return .ok(())
}
```

If a wrapper counts requests in progress, release the place in the `Drop` of
an object that the blocks capture. A block may never run, for example when
the body is too large. The server lets go of the blocks and the answer
before it reads and drops what a refused client still sends.

A reply in pieces is written after all these blocks have returned. To see
its end, or to change its bytes, wrap its block as well. This one compresses
and writes a line in a log:

```finch
import compress
import http

func zipped(_ answer: http.Answer, log: (String) -> Void) -> http.Answer {
    guard case let .pieces(_, run) = answer.body else { return answer }
    return answer.withHeader("Content-Encoding", "gzip").copy(body: .pieces(length: nil, { out in
        let sent = compress.gzipWriter(out).use { zip in run(http.BodyWriter.over(zip)) }.andThen { _ in out.flush() }
        log(if sent.isOk { "sent" } else { "broken" })
        return sent
    }))
}
```

`BodyWriter.over` gives the inner block a writer that ends in yours. Its
`flush` does nothing here, because gzip keeps data back until the end. Do not
compress a stream whose client waits for each part. For a wrapper that can
pass a flush on, use `BodyWriter.over(sink) { out.flush() }`.

After `out.flush()` the operating system has the bytes. That does not mean
that the client received them. If the server cancels the connection, only
exit actions run, and no line is written. For `HEAD` the block does not run,
so log that when you wrap.

### Serving a fixed number of requests

For a loopback test, use `serveOnce` for one connection, `serveN` for a
sequence or `serveConcurrent` for clients that need to make progress
together. You own the listener. Each helper closes the connections it
accepts. A count of zero returns immediately.

`serveConcurrent` stops accepting when it reaches the requested count or
the listener fails. It waits for all accepted connections to finish
before returning. A failed accept, refused or incomplete request, or failed
response write returns an error. A refused client still gets its answer. If several connections fail, you get the first
error the server recorded. For a long-running service, bound the number
of active connections with `Server.bind` instead.

### Serving until cancellation

A server owns its listener. At most 16 idle tasks wait for clients. When many
clients are here at once, the server starts more tasks, and those end when enough
others wait. So the cost follows the clients you have, and `maxInFlight` is only
the limit.

- **A waiting server keeps at most 16 tasks for clients, however large the limit is.**
  A small program with an idle server took about 9 MB on an Apple computer. Older
  versions kept a task for every place, which took 28 MB for 1,024 places and
  187 MB for 10,000.
- **A request costs about 4 microseconds more CPU time than in those versions** when
  many come at once. With fewer tasks that wait, the next one more often sleeps on
  another thread, which has to wake up. That was a tenth of a request that does
  almost nothing. A handler that does real work hides it.

A place is reserved before a connection is accepted and kept through parsing,
handling, writing and closing. **When all places are taken, more clients wait in the backlog of the
operating system.** If that is full too, a client is refused or tries again.
Use a positive `maxInFlight`, a positive header limit and a nonnegative
body limit. The defaults allow 65,536 header bytes and 16 MiB of body.
An oversized header or more than 512 header lines give `431`, and an oversized
body gives `413`. Empty lines before a request are skipped.
The parser checks declared and chunked lengths before reading the
payload. Invalid input only ends the affected connection. An HTTP/1.1 request
needs exactly one `Host`, which has only the characters of a host and a port, and its
target has no control characters. An HTTP/1.0 request has no `Transfer-Encoding`.
Otherwise the client gets `400`. Methods are compared exactly, so `delete` is
an unknown method and gets `501`. A proxy in front of the server reads the
same bytes, and these rules keep it from reading another request. For a `HEAD`
request the server sends the response headers and stops there, even
when the handler supplied a body or selected chunked transfer.

```finch
import http
import tasks
import time

func main() -> Result<Void, http.HttpError> {
    let router = http.Router.builder()
        .get("/health") { _ in http.Response.ok("ready") }
        .build()?
    let server = http.Server.bind("127.0.0.1:0", maxInFlight: 4, grace: time.Duration.milliseconds(500))?
    let stop = tasks.Cancellation()
    par let serving = server.serve(router, until: stop)
    let client = http.clientWithTransport(http.GreenHttp1Transport.direct())
    let reply = client.get(f"http://127.0.0.1:{server.localPort()}/health")
    stop.cancel()
    serving?
    precondition((reply?).status == 200)
    return .ok(())
}
```

A handler is not told when its client leaves. It keeps its place until it returns,
so give slow work a limit, for example with `tasks.withTimeout`. Only replies in pieces notice,
because writing fails, and [event streams](#sending-events-as-they-happen) also
end while they are silent.

Stopping closes the listener and wakes blocked accepts. Active requests
have `grace` to finish, by default 5 seconds. The server then cancels
remaining work and waits for all its tasks. A handler that waits for a request
of its own stops too. An unexpected listener failure
reaches the caller after cleanup. A server can start only once.

`http.withServer` does all of this for the time of a block, for example in a test. It
picks a free port and gives the address to the block:

```finch
import http

func router() -> Result<http.Router, http.HttpError> {
    http.Router.builder().get("/health") { _ in http.Response.ok("ready") }.build()
}

@Test
func isHealthy() {
    let reply = http.withServer(#require(router())) { address in
        http.get(address + "/health")
    }
    #expect(#require(#require(reply)).status == 200)
}
```

The outer `Result` tells whether the server ran, and the inner one is the value of the
block. The server stops when the block ends, also after `#require` or a cancellation.
For other limits or HTTPS pass a server of your own, as in
`http.withServer(router, on: server) { address in ... }`. The address then begins with
`https` if the server has a certificate. Many tests need no server at all:
`router.handle(request)` answers without a connection.

A client has `readTimeout` to send its headers, by default 30 seconds. With
HTTPS, the handshake has to fit in as well. This limit does not apply to the
body. A client that runs out of time gets `408` and gives up its place.

#### Clients that send slowly

A client has `bodyTimeout`, by default 60 seconds, to send each 16 KiB of its
body. The time counts only while the server waits for data. **A client that
sent a lot quickly gets no extra time for it.** If it goes silent, it gets
`408` after 60 seconds. A steady upload may take as long as it needs, so the
slowest possible one sends 16 KiB a minute. The limit ends with the body and
never applies to an upgraded connection. Pass `nil` to wait without a limit.

Older versions had one limit for the whole request, `readTimeoutMs`, and each
500 bytes bought another second. If you raised it to give uploads more
time, set `bodyTimeout` now.

#### Clients that read slowly

**This can cut off clients that worked before.** The server sends a reply
in pieces of 16 KiB. A client has `writeTimeout`, by default 60 seconds,
to take each piece. If it takes longer, the server closes the connection
in the middle of the reply and serves somebody else. Before, a client that
never read its reply kept its place for ever.

The time counts only while the server waits to send. It does not matter how
long your handler takes, or how long the whole reply takes. The operating
system reports progress in large steps, so a client that reads fewer than
about 3,000 bytes a second can be cut off as well. Raise the limit if you
serve large files over very slow links, or pass `nil` to wait without one.
After an upgrade, for example to a WebSocket, the limit no longer applies.

#### How a connection ends

Each connection serves one request. After the last byte of a reply, the server ends its
own direction and goes on reading until the client has closed too. It throws away what
arrives, up to 1 MiB, and waits at most two seconds. If it closed at once, a second
request or a stray line end from the client would make the system reset the
connection, and the client could lose the end of its reply.

This takes a place in `maxDropping` for a moment, described below, and no place in
`maxInFlight`. Such clients use at most half of these places. When they are taken, the server
closes at once.

#### Clients that are refused while they send

The server answers a body that is too large, or a request that it cannot
read, before everything has arrived. It then reads the rest and throws it
away, up to `dropWithin`, by default 30 seconds, and never longer than 5
seconds without data. Only then does it close. If it closed at once,
Firefox would show its own error page instead of the `413`, and some
browsers would send the request again.

This also applies when your handler answers before it has read the body.
When the server stops, it closes these connections at once.

These clients do not count toward `maxInFlight`. They have `maxDropping`
places, 64 by default. When all are taken, the server closes
the connection right after the answer. A place that is in use costs a task, a
descriptor and one small buffer. If you pass zero for `maxDropping` or `dropWithin`,
the server always closes at once.

Some clients ask before they send a body, with `Expect: 100-continue`.
`curl` does so for larger uploads. The server replies `100 Continue` when it
is ready to read. If it refuses the request from its headers, the client gets
the final answer and can keep its body. Any other expectation gets `417`.

If the process runs out of file descriptors, the server waits and tries
to accept again. It retries at least once a second and keeps serving the
connections it has. Keep `maxInFlight` and `maxDropping` together below the
descriptor limit so that clients queue instead. A handler that calls its own
server needs a second place. With none free, it waits for itself.

`request.peer` is the address that connected. Use it for rate limits and
access logs. Behind a proxy it is the proxy's address, so read
`X-Forwarded-For` only when `peer` is a proxy you run. A request you build
yourself has no peer. Set one with `withPeer` to test such a handler.

### Serving HTTPS

Pass a certificate and its key to `bind`. Every connection must then use TLS,
including WebSockets. A bad certificate or key fails here, before the server
starts.

```finch
import http
import tls

func bindSecure(certPem: String, keyPem: String) -> Result<http.Server, http.HttpError> {
    let identity = tls.TlsServerConfig.fromPem(certPem: certPem, keyPem: keyPem)
    return http.Server.bind("0.0.0.0:8443", maxInFlight: 256, tls: .some(identity))
}
```

The handshake counts toward `readTimeout`. The server reads the certificate
once, so restart it after a renewal. It speaks HTTP/1.1.

### Switching protocols on a server

For WebSockets, use [`websocket.accept`](websocket.md#accept-connections-on-a-server).
For another protocol, return an `UpgradeReply` from an `upgrade` route.
`.switching` sends the 101 response and gives your callback the socket.
Consume `pending` first. It holds any bytes that arrived with the request.
The server closes the socket when the callback returns. `.refused` sends
an ordinary response.

If you [wrap a router](#wrapping-a-handler) in your own `HttpHandler`,
forward `upgrade` as well. The default returns `nil`, which leaves the
request to `handle`. An upgrade route reached that way has no connection to
hand over and answers `501`.

```finch
import http

struct Named { let inner: http.Router }

impl http.HttpHandler for Named {
    func handle(_ request: http.Request) -> http.Response { self.inner.handle(request) }
    func begin(_ request: http.Request) -> http.Intake { self.inner.begin(request) }
    func refused(_ refusal: http.Refusal) -> http.Answer { self.inner.refused(refusal) }
    func upgrade(_ request: http.Request) -> http.UpgradeReply? { self.inner.upgrade(request) }
}

func main() -> Result<Void, http.HttpError> {
    let router = http.Router.builder().upgrade("/shout") { _ in
        .switching(http.Headers.empty().set("Upgrade", "shout"), { peer in
            let text = String.fromUtf8(peer.pending) ?? ""
            _ = peer.socket.writeBytes(text.uppercased().utf8.toArray())
        })
    }.build()?
    let request = http.Request.get("/shout").withHeader("Connection", "Upgrade").withHeader("Upgrade", "shout")
    precondition(Named(inner: router).upgrade(request).isSome)
    return .ok(())
}
```

The server considers an upgrade only for an HTTP/1.1 GET without a body
that names a protocol. Other requests go straight to `handle`.

### Reading a response in chunks

`withResponseBody` gives the callback a `ResponseHead` and a borrowed
`BodyReader`. Read from it as a [byte source](io.md#copying-bytes-with-a-limit).
Only an empty successful read means EOF. The mock below delivers two
chunks and the pump writes both.

```finch
import bytes
import http
import io

func main() -> Result<Void, http.BodyError<IOError>> {
    let mock = http.MockHttpTransport.create()
    let head = http.ResponseHead(status: 200, headers: http.Headers.empty())
    mock.always(.get, "/file", .chunks(head, ["ab".utf8.toArray(), "c".utf8.toArray()]))
    let client = http.clientWithTransport(mock)
    let request = http.Request.get("https://example.test/file")
    let out = bytes.ByteWriter.empty()
    let count = client.withResponseBody(request) { response, body in
        precondition(response.status == 200)
        let limited = io.limitReader(body, maxBytes: 3)
        return io.pumpBytes(from: limited, to: out)
    }?
    precondition(count == 3 && out.toBytes() == "abc".utf8.toArray())
    return .ok(())
}
```

The green HTTP/1.1 transport supports streaming over plain TCP and TLS.
It handles fixed lengths, chunked framing and bodies delimited by
connection close. It decodes gzip incrementally, so a byte limit counts
the decoded payload. A slow sink delays the next network read.
`writeHttp1Body(socket, head: head, body: source)` streams an
`io.ByteReader` to an HTTP/1.1 peer using chunked framing. It borrows
the socket. Use `socket.use` around the exchange if that reply ends
the connection.

When you already have a `ResponseStream` from a transport, call
`response.use`. As with `withResponseBody`, Finch closes the reader
when the block returns, even if you only needed the first byte.

```finch
import http
import io

func main() -> Result<Void, http.HttpError> {
    let mock = http.MockHttpTransport.create()
    mock.always(.get, "/file", .respond(http.Response.ok("abc")))
    let response = mock.openResponse(http.Request.get("https://example.test/file"))?
    let first = response.use { head, body in
        precondition(head.status == 200)
        return body.read(1)
    }
    precondition(first == .ok([97]))
    return .ok(())
}
```

Use `T: http.StreamingTransport` for a generic client that needs this
operation. Header, bearer-token and retry middleware preserve the
capability. The buffered native transport supports `send`. **Reject**
`withResponseBody` on a client wrapping that transport.

Handle `.request(HttpError)` for request failures and timeouts,
and `.consumer(E)` for errors returned by the callback. A retry may
happen before the callback starts. Once it starts, it runs at most
once. Returning early, failing or cancelling closes the response.

**Reject** returning a reader from either block or saving it in a field, outer binding or
escaping closure. The connection belongs to this callback. Return the
head, bytes or a computed result.

```finch,compile_fail
import http
import io

func invalid() {
    let request = http.Request.get("https://example.test/file")
    let client = http.mockClient()
    let _: Result<http.BodyReader, http.BodyError<IOError>> =
        client.withResponseBody(request) { _, reader in .ok(reader) }
}
```
