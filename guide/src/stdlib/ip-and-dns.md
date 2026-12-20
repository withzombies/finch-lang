# IP addresses and DNS (`ip`, `dns`)

[API reference](../api/index.md) · [`ip`](../api/ip.md) · [`dns`](../api/dns.md)

A numeric address is a value. Parsing or formatting it needs no network
access. A host name can refer to several addresses. Use `io.Socket.connect`
to open a connection, `dns.lookup` to inspect the operating system’s
answers, or `DnsClient` to ask a particular server for DNS records.

## Numeric addresses and networks

```finch
import ip

func main() -> Result<Void, AddressError> {
    let home = IpAddress.parse("192.0.2.25")?
    let block = IpPrefix.parse("192.0.2.0/24")?
    precondition(block.contains(home))
    precondition(IpPrefix.containing(home, length: 24) == .ok(block))
    precondition(IpAddress.fromBytes(home.bytes()) == .ok(home))
    let peer = SocketAddress.parse("[2001:0db8:0:0:0:0:0:7]:443")?
    print(peer.description())
    return .ok(())
}
```

This prints `[2001:db8::7]:443`. Use the checked factories below for all
three immutable, hashable types. A failed factory returns `AddressError`.

| Value | Construction | Inspection |
| --- | --- | --- |
| `IpAddress` | `parse(_:)`, `fromBytes(_:)` | `bytes()` gives 4 or 16 octets in network order. `family()` returns `.ipv4` or `.ipv6`. Use `isLoopback()`, `isMulticast()` and `isUnspecified()` for classification. |
| `IpPrefix` | `parse(_:)`, `containing(_:length:)` | `network()`, `length()`, `contains(_:)` and `overlaps(_:)` compare only within one family. |
| `SocketAddress` | `parse(_:)`, `of(_:port:)`, `of(_:port:zone:)` | `address()`, `port()` and `zone()`. An IPv6 zone participates in equality. |

IPv4 text uses four decimal octets. A leading zero is valid only in an
octet written as `0`. IPv6 prints lowercase hexadecimal and compresses
the leftmost longest run of at least two zero words. IPv4-mapped IPv6
addresses stay distinct until `unmapped()` converts them.

**Reject** `IpPrefix.parse("192.0.2.25/24")` with `.hostBitsSet`. The
final eight bits are nonzero. `containing(_:length:)` deliberately
clears those bits. A length of zero matches every address of the
prefix’s own family. Maximum lengths are 32 and 128.

A bare IP address has no brackets, scope or port. An endpoint encloses
an IPv6 host in brackets. `[fe80::1%en0]:443` keeps its interface name
until connection or bind. A port of zero requests an ephemeral bind.
Destinations require ports 1 through 65535.

Write the zone delimiter as `%25` inside an HTTP URL, for example
`https://[fe80::1%25En0]/`. The green HTTP transport uses the
case-sensitive zone `En0` for the local connection and sends
`[fe80::1]` in the Host header. It checks the TLS identity `fe80::1`.
A local interface name has no meaning to a remote proxy. SOCKS5
requests carry plain numeric addresses as 4 or 16 bytes. Names
stay names so the proxy can look them up.

```finch
import ip
import io

func main() {
    precondition(IpAddress.parse("300.1.1.1").isErr)
    precondition(SocketAddress.parse("::1:443").isErr)
    precondition(HostPort.parse("[bad::ip]:443").isErr)
    precondition(HostPort.parse("birds.test:443").isOk)
    precondition(SocketAddress.parse("birds.test:443").isErr)
}
```

## Name service and connection attempts

`dns.lookup(_ host: String, timeoutMs: Int)` returns
`Result<[IpAddress], ResolveError>`. A literal returns one address.
For a name, Finch asks the operating system for both address families.
It preserves the order and removes exact duplicates. This can use a
hosts file or local cache, so the result carries no DNS time to live.

```finch
import ip
import dns

struct LocalBirds {
    let address: IpAddress
}

impl HostResolver for LocalBirds {
    func lookup(_ host: String, timeoutMs: Int) -> Result<[IpAddress], ResolveError> {
        if timeoutMs <= 0 { return .err(.timedOut) }
        if host == "birds.test" { return .ok([self.address]) }
        return .err(.notFound(host))
    }
}

func firstAddress<R: HostResolver>(_ host: String, using resolver: R)
    -> Result<IpAddress, ResolveError> {
    let all = resolver.lookup(host, timeoutMs: 1500)?
    guard let first = all.first else { return .err(.noAddresses(host)) }
    return .ok(first)
}

func main() -> Result<Void, AddressError> {
    let address = IpAddress.parse("192.0.2.7")?
    let local = LocalBirds(address: address)
    precondition(firstAddress("birds.test", using: local) == .ok(address))
    precondition(firstAddress("192.0.2.7", using: Resolver.system()) == .ok(address))
    return .ok(())
}
```

An absolute name retains its final dot. Supply ASCII labels, including
A-labels such as `xn--caf-dma.example`. Malformed literals, NUL bytes and
invalid names produce `.invalidHost`. Unconverted international text
produces `.internationalName`.

A separate bounded pool runs at most four system lookups with 32 queued.
When the queue fills, green threads park in arrival order. A slot opening,
cancellation or timeout wakes the relevant caller. The timeout includes
queueing. Cancellation removes pending work and releases its place. A
running system call may finish later and keeps its worker until it does.
The runtime discards its result without waking a later operation.

[Socket.connect(host:port:timeoutMs:)](io.md#iosocket) spends a single
budget on lookup and TCP. It alternates families, keeping their internal
order, and starts another attempt on failure or after 250 ms. At most
two sockets compete. The first usable socket wins and the others close.
The string and numeric convenience calls use 30 seconds. An enclosing
task deadline can shorten that budget. `IOError.other` preserves the
lookup stage in its message.

## Asking a particular DNS server

Choose the connection when you create a `DnsClient`. The question and
the returned `DnsAnswer` stay the same across transports.

| Constructor | When to use it |
| --- | --- |
| `DnsClient.at(server)` | Start with [UDP](io.md#udp-datagrams). If the matching reply is truncated, retry that question once over TCP within the same time budget. |
| `DnsClient.tcp(server)` | Use TCP immediately, for example on a network that blocks UDP. The client frames one question and one answer with two-byte lengths. |
| `DnsClient.https(url)` | Ask an HTTPS resolver using a binary POST. Construction returns a `Result` so you can catch an invalid endpoint before sending a question. |

The first two forms take a numeric `SocketAddress` with a nonzero
port. Ordinary DNS over UDP or TCP does not authenticate the server.
UDP uses a connected socket to accept packets only from the configured
peer. All three transports check the response ID and question. A
truncated answer on TCP or HTTPS fails with `.protocolError`.
The client keeps no cache.

```finch
import dns
import ip

func addresses(_ server: SocketAddress) -> Result<[DnsRecord], ResolveError> {
    let reply = DnsClient.at(server).query("birds.test.", type: .a, timeoutMs: 500)?
    return .ok(reply.records)
}

func main() -> Result<Void, AddressError> {
    let server = SocketAddress.parse("192.0.2.53:53")?
    let automatic = DnsClient.at(server)
    let direct = DnsClient.tcp(server)
    // A zero timeout expires before either client sends a packet.
    precondition(automatic.query("birds.test", type: .a, timeoutMs: 0) == .err(.timedOut))
    precondition(direct.query("birds.test", type: .a, timeoutMs: 0) == .err(.timedOut))
    return .ok(())
}
```

### DNS over HTTPS

Pass the full [RFC 8484](https://www.rfc-editor.org/rfc/rfc8484.html)
endpoint. A provider's JSON lookup URL can be different. For example,
[Google Public DNS](https://developers.google.com/speed/public-dns/docs/doh)
accepts wire messages at `/dns-query`. This function runs the query only
when called, so you can compile the example offline.

```finch
import dns

func lookupMail(_ name: String) -> Result<[DnsRecord], ResolveError> {
    let resolver = DnsClient.https("https://dns.google/dns-query")?
    let reply = resolver.query(name, type: .mx, timeoutMs: 3000)?
    return .ok(reply.records)
}
```

Finch sends `application/dns-message` with DNS ID zero. HTTPS matches the
response to the request. The native HTTP client verifies the server
certificate and may use system DNS to locate the resolver itself. It
doesn't follow redirects or retry the question in plaintext. A failed
HTTP operation returns `.httpsTransport` or `.timedOut`. A non-2xx
response returns `.httpStatus`, even if it looks like a DNS answer.
Only a valid DNS reply can say that the name doesn't exist.

To test without a network, pass a transport and check the recorded request.

```finch
import dns
import http

func main() -> Result<Void, ResolveError> {
    let mock = http.MockHttpTransport.create()
    mock.on(.post, "/dns-query", respond: http.Response.statusOnly(503))
    let client = DnsClient.https("https://dns.example/dns-query", using: mock)?
    let reply = client.query("birds.test.", type: .a, timeoutMs: 1000)
    precondition(reply == .err(.httpStatus(503)))
    let request = mock.recordedRequests()[0]
    precondition(!request.followRedirects)
    precondition(request.headers.contentType() == .some("application/dns-message"))
    return .ok(())
}
```

### Reading a DNS answer

A `DnsAnswer` holds `records`. Each `DnsRecord` has `name`, `ttl` in
seconds as `UInt32`, and `data`. Zero is a real TTL. The answer includes
applicable aliases and the requested records. An empty answer is valid.

| `RecordType` | `RecordData` payload |
| --- | --- |
| `.a`, `.aaaa` | One `IpAddress` |
| `.ptr`, `.cname` | An absolute name |
| `.mx` | Preference and exchange name |
| `.srv` | Priority, weight, port and target name |
| `.txt` | Original character strings as `[[UInt8]]`, including binary data |

System lookup distinguishes `.notFound` and `.noAddresses` when the OS
can. Explicit queries preserve `.nxDomain`. Both paths report
`.timedOut` for an exhausted operation budget, and carry numeric codes in
`.temporaryFailure`, `.resolverFailure` and `.refused`. A malformed
response or a failed truncated-response fallback produces
`.protocolError`. Replies are limited to 65,535 bytes and 256 records
across sections, with at most eight alias links and 32 compression
jumps per name.
