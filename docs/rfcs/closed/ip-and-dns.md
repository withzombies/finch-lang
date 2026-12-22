# RFC — IP addresses, host names and DNS on green threads

**Status** — Implemented in [`ip` and `dns`](../../../guide/src/stdlib/ip-and-dns.md),
with [socket and listener integration](../../../guide/src/stdlib/io.md#iosocket).
[Local fixtures](../../../crates/finch-rt/src/io/network_tests.rs) exercise
saturated resolver workers and both address families. The [native client
suite](../../../crates/finchc/tests/plan_milestones_e2e.rs) uses loopback DNS.
[SQL and Redis](../../../guide/src/stdlib/sql-and-redis.md) use the shared
host and port parser, including for IPv6 proxy targets.

## A connection should read like a connection

Most programs should keep writing `io.Socket.connect`.
An application that wants to inspect addresses first can explicitly
ask the system resolver. A diagnostics tool can ask a DNS server for
records, including their TTLs.

```finch
import io
import ip
import dns

func showAddresses(_ host: String) -> Result<Void, ResolveError> {
    let addresses = dns.lookup(host, timeoutMs: 1500)?
    for address in addresses {
        print(address.description())
    }
    return .ok(())
}

func connectToBirds() -> Result<Socket, IOError> {
    io.Socket.connect("birds.test:443")
}
```

With a fixture that returns `2001:db8::7` and `192.0.2.7` in that
order, `showAddresses("birds.test")` prints both. Connecting tries
viable addresses within one budget. A TCP connection to port 443
by itself has no TLS. For HTTPS, `tls.connectHttps("birds.test")`
retains that name for server identity even after choosing an address.

## Checking endpoint syntax

The following program only parses strings. It makes no network calls.

```finch
import io
func main() {
    for raw in ["finch.test:443", "[::1]:443", "[bad::ip]:443", "localhost:0"] {
        match HostPort.parse(raw) {
            case let .ok(pair) => print(pair.format())
            case .err(_) => print("invalid")
        }
    }
}
```

It prints `finch.test:443`, `[::1]:443`, `invalid` and `invalid`.
[HostPort](../../../stdlib/io/path_and_addr.finch) validates IPv6 inside
brackets and accepts destination ports 1 through 65535.
[Direct TCP](../../../crates/finch-rt/src/io/dial.rs) resolves names under
one deadline. [SOCKS5](../../../stdlib/io/transport.finch) passes remote
names to the proxy and encodes both numeric families. The native
HTTP transport delegates resolution to libcurl.

## Part one — pure address values

Parsing, formatting, hashing and checking a prefix cannot
block. All values are immutable, comparable for equality and hashable.
Construct them through checked factories so an invalid byte count,
address or prefix can never become a valid value by memberwise init.

```finch
import ip

func main() -> Result<Void, AddressError> {
    let home = IpAddress.parse("192.0.2.25")?
    let block = IpPrefix.parse("192.0.2.0/24")?
    precondition(block.contains(home))
    let peer = SocketAddress.parse("[2001:0db8:0:0:0:0:0:7]:443")?
    print(peer.description())
    return .ok(())
}
```

Print `[2001:db8::7]:443`. Follow [RFC 5952](https://www.rfc-editor.org/rfc/rfc5952.html)
for IPv6 rendering. Accept all valid IPv6 spellings. Compress the
longest zero run of length at least two, choose the leftmost tie and
use lowercase hexadecimal. Insert brackets only at an endpoint.

| Type | Operations | Invariant |
| --- | --- | --- |
| `IpAddress` | `parse`, `fromBytes`, `bytes()`, `family()`, `isLoopback()`, `isMulticast()`, `isUnspecified()`, `unmapped()` | Exactly four or sixteen octets in network order. |
| `IpPrefix` | `parse`, `containing(address, length:)`, `network()`, `length()`, `contains`, `overlaps` | Bits after the prefix are zero. Length 0…32 or 0…128 by family. |
| `SocketAddress` | `parse`, `of(address, port:)`, `address()`, `port()`, `zone()`, `description()` | Numeric host, optional IPv6 scope and port 0…65535. |
| `io.HostPort` | `parse`, `format`, `host`, `port` | A destination that can still contain a host name. Port 1…65535. |

IPv4 text has four decimal components from 0 through 255, with no
leading zeros except the single digit zero. No whitespace trimming,
short forms, port or brackets in an address. Reject embedded NUL
and invalid dotted numerals before lookup. `IpPrefix.parse` rejects
a network with host bits set. `containing` explicitly masks those
bits. Neither method enumerates hosts. Keep mapped IPv6 addresses
distinct for equality and prefix membership until `unmapped()` is
requested. A prefix of length zero still matches only its own family.

Support a scope such as `[fe80::1%en0]:443` on the endpoint. Keep it
out of the bare address. Retain the zone in endpoint equality and
resolve an interface name only when connecting. Reject an empty zone
or one on IPv4. Keep URI escaping in `uri`, following the scope
distinction in [RFC 4007](https://www.rfc-editor.org/rfc/rfc4007.html).
Allow port zero for an ephemeral bind. Reject it for connect.

[Go netip](https://pkg.go.dev/net/netip) provides a compact value model
and explicit unmapping. [Python ipaddress](https://docs.python.org/3/library/ipaddress.html)
distinguishes network validation from constructing a containing network.
Use private fixed-width storage, for example two `UInt64` words plus a
family tag, with [explicit byte order](endianness.md) at the boundary.
Do not store a heap array merely to compare or route an address.

## Part two — system lookup and DNS queries

`dns.lookup(_ host: String, timeoutMs: Int) -> Result<[IpAddress], ResolveError>`
uses the system’s name service, respects its order and removes exact
duplicates. A literal returns one address without a worker or packet.
A system success has at least one address. Preserve a final dot on
an absolute name. Reject malformed literals and byte strings containing
NUL. Initially accept ASCII DNS labels including A-labels. Return an
explicit error on unconverted international names. Do not silently
lowercase arbitrary Unicode or invent an IDNA policy.

Provide `Resolver.system()` and a `HostResolver` trait for applications
that need substitution. Use the same labels as the convenience call.
A generic helper permits an in-memory resolver in tests.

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
```

Use a separate `DnsClient` for explicit DNS. `DnsClient.at(server)`
takes a numeric endpoint so configuring a resolver cannot require
resolving the resolver. Start with A, AAAA and PTR, then CNAME,
MX, SRV and TXT. A records answer contains addresses and TTLs.
`dns.lookup` can use hosts files, caches and local services whose
answers have no DNS TTL. Never fabricate one.

| Situation | Outcome |
| --- | --- |
| Valid name with no usable records | Typed `.noAddresses` for host lookup. A DNS response can be successful with no records of the requested type. |
| Unknown name | `.notFound` when known. Preserve NXDOMAIN for an explicit query. |
| Failure of the resolver, temporary failure, refusal | Separate error cases, with the underlying code when available. |
| Malformed reply, truncation with failed fallback | Protocol error. Never return partially decoded records as a complete answer. |
| Queue saturation or expired deadline | Wait within the caller’s remaining budget or return `.timedOut`. Never spawn unbounded threads. |
| Parent cancellation | Normal Finch cancellation. Never reinterpret it as a missing host or initiate a retry. |

A system lookup might not distinguish NXDOMAIN from no data. Report
only what the selected backend knows. The first release adds no
second process-wide cache. A later explicit DNS cache must honor
positive and [negative caching](https://www.rfc-editor.org/rfc/rfc2308.html),
include the resolver identity, class, name and record type in keys,
use a monotonic clock and bound memory. A TTL of zero gives no reuse.

## Why Go has two resolvers

[Go’s net package](https://pkg.go.dev/net#hdr-Name_Resolution) explains
the scheduling cost. Direct DNS over pollable sockets can park only
the goroutine. A C resolver may tie up an OS thread until it returns.
Go also keeps a system path, limits concurrent native calls and
[selects it for Darwin](https://go.dev/src/net/conf.go). This matters
on Finch’s first target. A machine may have a private network with
its own search domains or per-interface resolvers. Sending all
queries to a single DNS server can change which hosts resolve.

Follow the [distinction in Node’s DNS API](https://nodejs.org/api/dns.html#implementation-considerations)
between OS name service and direct queries. Start with system lookup.
Direct DNS is useful for record queries and explicitly configured
resolvers. Never switch from one policy to the other because one
backend is slow.

## One slow resolver must not freeze the scheduler

The [system resolver](../../../crates/finch-rt/src/io/resolver.rs) owns a pool
of four workers with room for 32 queued jobs. Concurrent lookups have
independent requests. A caller waiting for capacity joins a FIFO without
allocating a worker job. A vacancy wakes the head, which keeps its turn
until submission or cancellation. Cancellation after dispatch leaves
ownership with the worker. [Native scheduler tests](../../../crates/finch-rt/src/io/network_tests.rs)
exercise cancellation on both sides of the grant and pool shutdown.
[Bounded checks](../../../crates/finch-rt/src/kani_proofs/network.rs) cover
admission, job ownership, masks and address copies.

[Explicit queries](../../../stdlib/dns/transport.finch) use Finch's connected
UDP socket, TCP stream, authenticated TLS stream or [binary HTTP POST](../../../stdlib/dns/https.finch).
All four transports share one [Finch packet encoder and decoder](../../../stdlib/dns/wire.finch).
This keeps question matching, compression, typed records and alias limits
in the library. Only `dns.lookup` needs a DNS-specific runtime function.
The [packet tests](../../../stdlib/dns/wire_tests.finch) exercise every short
prefix of a reply. The [transport tests](../../../stdlib/dns/transport_tests.finch)
check peer filtering, trust, timeouts and split TLS records.

### Runtime requirements

1. Parse literals first. For a name, submit an owned request to a
   bounded resolver queue using the [existing blocking pool model](../../../crates/finch-rt/src/sched/blocking_pool.rs).
   Give lookup a separate concurrency limit and reserved capacity
   for non-DNS jobs. With one worker available, give DNS a dedicated
   bounded worker instead of monopolizing file I/O. Waiting for a
   slot parks the green thread. A common monotonic deadline includes
   queue time.
2. A native worker calls `getaddrinfo` for both address families,
   converts the returned list into owned address values and always
   calls `freeaddrinfo` once on success. Follow [the socket address
   API](https://www.rfc-editor.org/rfc/rfc3493.html). Do not hand a
   suspended task’s stack address or borrowed name to the worker.
   Map native errors before leaving the worker.
3. A waiter can cancel before dispatch, finish first or time out
   while a native call runs. Choose a single winner. An abandoned
   native call keeps its worker permit and owned data until it
   actually returns. Discard a late result once. A deadline is a
   limit on the caller’s wait. It cannot forcibly interrupt all
   system resolvers. [Tokio’s blocking task documentation](https://docs.rs/tokio/latest/tokio/task/fn.spawn_blocking.html)
   describes the same limitation.
4. If sharing a lookup across callers is worthwhile, give each waiter
   a separate deadline. Dropping one waiter leaves the others live.
   Drop queued work when its last waiter disappears. No callback may
   target a returned stack frame. Do not hold a lock while resolving,
   copying a result into a Finch value or waking a task.
5. Build explicit DNS on the public nonblocking socket interfaces.
   Validate the reply source, transaction and question.
   Enforce label, packet, record and decompression limits, reject
   pointer cycles and check every length before advancing. Retry a
   truncated UDP answer over length-prefixed TCP within the same
   deadline. Bound retries and alias depth. Use [RFC 1035](https://www.rfc-editor.org/rfc/rfc1035.html)
   as the wire reference. Keep the packet code in Finch. Use
   [strict DNS over TLS](https://www.rfc-editor.org/rfc/rfc7858.html)
   or [DNS over HTTPS](https://www.rfc-editor.org/rfc/rfc8484.html) when
   the peer must be authenticated. Never downgrade to a plaintext query.

## How it connects to the rest of Finch

Add IPv6 native address conversion, bind, connect, peer inspection
and listener support across kqueue and Linux polling paths. Build a
tagged address with owned octets, port and scope ID. Set the port’s
network order exactly once. Keep OS structure layout inside Rust.

Offer `Socket.connect(address:)` for an already numeric destination
and `Socket.connect(host:port:timeoutMs:)` for names. Use the existing
string call as a checked convenience. Map lookup failures into
`IOError` without losing the stage. Follow [Happy Eyeballs](https://www.rfc-editor.org/rfc/rfc8305.html)
for staggered attempts, retaining order within each family. Start
the first candidate immediately. Start the next promptly on failure
or after the fallback delay, initially 250 ms. Bound simultaneous
attempts. The first usable socket wins. Cancel and close the rest.
A single budget covers lookup and every connection attempt.

Keep a hostname intact for TLS verification and HTTP authority.
A proxy configured for remote resolution must receive the name
without a local lookup. Send numeric IPv6 in the SOCKS5 IPv6 field.
Keep URI brackets and literal IPv6 separate from TLS names. Retain
`localhost` behavior in offline tests.

[SQL](../../../stdlib/sql/sql.finch), [Redis](../../../stdlib/redis/redis.finch)
and [HTTP](../../../stdlib/http/http.finch) use the same checked endpoint and
[SOCKS5 encoder](../../../stdlib/io/transport.finch). The SQL and Redis test
proxies round-trip IPv6 over in-memory streams. HTTP decodes the URI
zone on the dial path only and preserves interface case in redirects.

## Acceptance

- Reject `"300.1.1.1"`, `"[bad::ip]:443"`, `"::1:443"` as an
  unbracketed endpoint, invalid zones, ports above 65535 and
  IPv6 prefixes longer than 128. Cover /0, /32, /128, mapped
  addresses, equal-length zero runs and exact byte round trips.
- Use a fake resolver, fake clock, loopback listeners and a local
  DNS fixture. Never depend on public DNS in the test suite.
  Confirm numeric addresses generate no queries, both families
  connect, IPv6 failure falls back, and only one socket survives.
- Block every resolver worker, leave one scheduler worker, and prove
  a timer, an unrelated file read and a ready socket still complete.
  Cancel queued and running lookups at every transition. Check
  bounded jobs, one release, no stale wake and no double free.
  Distinguish system timeouts from DNS failures.
- Run native tests on all three targets. Include malformed replies,
  compressed names and TCP fallback. Use [bounded verification](../../kani-regressions.md)
  for address masks, integer reads at arbitrary offsets and request
  ownership. Use Miri for memory ownership. The actual resolver’s behavior and
  scheduler progress require real integration tests.
