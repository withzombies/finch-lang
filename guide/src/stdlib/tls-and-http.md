# Pluggable Transports, TLS & HTTP (`io`, `tls`, `http`)

```finch
import io
import tls
import http
```

Finch separates **byte-stream transports** (`io.ByteTransport`, `io.StreamConnector`), **sans-IO TLS 1.3/1.2 encryption** (`tls`), and **composable HTTP/1.1, HTTP/2, and HTTP/3 clients and servers** (`http`), allowing transparent proxy chaining (SOCKS5, HTTP `CONNECT`) and mid-stream STARTTLS upgrades across any green-thread socket or in-memory test pipe.

---

## Pluggable Byte Transports & Proxies (`import io`)

Alongside [`io.Listener` and `io.Socket`](io.md) (which support binary `socket.writeBytes(_:)` and `file.writeBytes(_:)`), `import io` exports pluggable transport and proxy primitives:

| Type / Trait | Description |
| :--- | :--- |
| `ByteTransport` | Uniform `read`, `readExact`, `readLine`, `writeAll`, `flush`, `close` interface. |
| `StreamConnector: Send` | Composable dialer trait (`associatedtype Transport: ByteTransport`, `connect(_ address: String)`). |
| `SocketTransport` / `MemoryDuplexTransport` / `RecordingTransport<Inner>` | Buffered `io.Socket` transport, `Send` in-memory duplex pipe (`pair()`), and traffic recorder. |
| `TcpConnector` / `Socks5Connector<Inner>` / `HttpConnectConnector<Inner>` | Direct TCP, RFC 1928/1929 SOCKS5 (IPv4 + domain, no-auth & username/password), and HTTP `CONNECT` tunnel connectors (freely nestable!). |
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
| `TlsSession` | Low-level sans-IO state machine (`feedCiphertext`, `writePlaintext`, `sendCloseNotify`, `info`). |

```finch
import tls

func buildClientConfig() -> tls.TlsClientConfig {
    return tls.TlsClientConfig.defaultWebpki().withAlpn(["h2", "http/1.1"])
}
```

---

## HTTP/1.1, HTTP/2 & HTTP/3 (`import http`)

`http` provides a `requests`-style client (`Client<T: HttpTransport>`), composable middleware (`BearerAuthTransport`, `DefaultHeadersTransport`, `RetryingTransport`), a pure-Finch concurrent HTTP/1.1 server (`serveOnce`, `serveN`, `serveConcurrent`), and complete RFC codecs for **HTTP/2** (RFC 9113 + RFC 7541 HPACK with dynamic table & Huffman decoding) and **HTTP/3** (RFC 9000 QUIC varints + RFC 9114 framing + RFC 9204 QPACK).

| API | Description |
| :--- | :--- |
| `Method`, `Url`, `Headers`, `Request`, `Response`, `HttpError` | Value-type HTTP primitives with case-insensitive headers and JSON helpers (`Response.json`, `Request.json`). |
| `HttpTransport: Send` | Pluggable transport trait implemented by `NativeHttpTransport` (`libcurl` HTTPS/H1.1/H2/H3), `GreenHttp1Transport` (pure-Finch H1.1 with chunked transfer, automatic `compress.gunzip`, redirects, SOCKS5 & HTTP `CONNECT` proxies), and `MockHttpTransport`. |
| `Client<T>` & top-level helpers | `defaultClient()`, `resilientClient(...)`, `bearerClient(token:...)`, `mockClient(...)`, `clientWithTransport`, `clientWithBaseUrl`, `get`, `postText`, `postJson`, `getJson`, `send`. |
| Client aliases & fluent builders | `NativeClient`, `ResilientClient`, `AuthenticatedClient`, `MockClient`, plus `.withBaseUrl`, `.withDefaultHeaders`, `.withDefaultHeader`, `.withUserAgent`, `.withBearerAuth`, `.withRetries`. |
| Server | `serveOnce`, `serveN`, `serveConcurrent<H: HttpHandler>`. |
| HTTP/2 & HTTP/3 Codecs | `H2Frame`, `h2DecodeFrame`, `hpackEncode`, `HpackDecoder`, `quicVarintEncode`/`Decode`, `H3Frame`, `qpackEncode`/`Decode`. |

```finch
import http

func buildRequest() -> http.Request {
    return http.Request.get("https://api.example.com/v1/health")
        .withHeader("Accept", "application/json")
}

func buildClients() -> (http.ResilientClient, http.AuthenticatedClient, http.MockClient) {
    let resilient = http.resilientClient(userAgent: "my-app/1.0")
    let authed = http.bearerClient(token: "tok_123")
    let mock = http.mockClient([("/health", http.Response.ok("ok"))])
    return (resilient, authed, mock)
}
```
