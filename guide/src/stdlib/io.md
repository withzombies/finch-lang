# Non-Blocking I/O & Paths (`io`)

[API reference](../api/index.md) · [`io`](../api/io.md) · [`prelude`](../api/prelude.md)

A network address can be checked before opening a socket. IPv6 addresses
need brackets when you add a port.

```finch
import io

func main() -> Result<Void, io.AddrParseError> {
    let local = io.HostPort.of("::1", port: 8080)?
    precondition(local.format() == "[::1]:8080")
    precondition(io.HostPort.parse("[::1]:70000").isErr)
    return .ok(())
}
```

Finch separates **task-local file handles** (`File`, `Reader`) from **handles for many tasks** (`SharedFile`, `Listener`, `Socket`, `UdpSocket`). Socket waits use `kqueue` on macOS and `io_uring` on Linux, freeing the worker to run another task. When Linux cannot create a ring because the system call is unavailable or blocked, the runtime uses `epoll` for sockets and can send file work to a blocking pool. Fallible operations here return `Result<T, IOError>`.
A local handle can close on final release. Choose [`.use` or a named
helper](resource-lifetimes.md) when you need it closed before continuing.

> **Guide:** See [Files, TCP and UDP](../files-and-networking.md) for a walkthrough of files, TCP streams and UDP datagrams.

---

## `IOError`

```finch
pub enum IOError {
    case closed
    case unsupported
    case notFound
    case other(String)
    case limitExceeded
}
```

`IOError` is shareable. Match the cases when choosing how to recover.
To report one, print it. The text is a short explanation, or the detail
that a file, socket or HTTP reader put in `.other`. Use `!r` to see which
case it is. Neither form needs `import io`.

```finch
func main() {
    let limit: IOError = .limitExceeded
    let disk: IOError = .other("disk full")
    assert(f"{limit}" == "byte limit exceeded")
    assert(f"cannot save: {disk}" == "cannot save: disk full")
    assert(f"{disk!r}" == "IOError.other(\"disk full\")")
}
```

---

## Files & Positional Readers (`File` & `Reader`)

Choose the API by how long the file should stay open.

| What you need | What to use | When the file closes |
| --- | --- | --- |
| The whole file in one value | [`fs.readString` or `fs.readBytes`](fs-and-process.md) | The library manages the handle. |
| One read-only cursor for a block | `io.withReader(path) { input in … }` | When the block finishes, including on error or cancellation. |
| A file and possibly several cursors for a block | `io.withFile(path) { file in … }` | When the block finishes, even if a reader escapes. |
| An open file you own and want to close now | `file.use { input in … }` | At block exit, including on error or cancellation. |
| A file or reader to keep or return | `io.File.openReadOnly(path)?` or `io.File.open(path)?` | At the last release of the file and all its readers, or earlier if you call `file.close()`. |
| One open file for several tasks | [`io.SharedFile.open(path)?`](#iosharedfile) | At the last release of the file and all its readers. |

`File` and `Reader` are task-local. An alias shares its original cursor.
Each `file.reader()` gets an independent position at byte zero, or at the byte
in `file.reader(at:)`, and retains the same open file. Closing the file also closes every reader, including
one with buffered data. See [when a file closes](../files-and-networking.md#when-does-the-file-close).

Any number of tasks can use files at once. The system works on a limited
number of calls at a time, and the other tasks wait in line. A cancellation or
the end of [`tasks.withTimeout`](tasks.md) ends that wait too. Closing a file
never waits in line, so the last release of a file is always immediate.

### `io.File`

| Member | Signature | Safe in `onExit` | Description |
| :--- | :--- | :---: | :--- |
| `File.openReadOnly` | `static func openReadOnly(_ path: String) -> Result<File, IOError>` | No (parks) | Opens an existing file for reading only. |
| `File.open` | `static func open(_ path: String) -> Result<File, IOError>` | No (parks) | Opens an existing file for reading and writing. Retries read-only if access is denied or the file system is read-only. A later write can still fail. |
| `readLine` | `func readLine() -> Result<String, IOError>` | No (parks) | Reads from the shared file position and omits the line feed. Both a blank line and the end of the file can return `.ok("")`. |
| `readAll` | `func readAll() -> Result<String, IOError>` | No (parks) | Reads remaining UTF-8 contents until EOF. |
| `writeAll` | `func writeAll(_ text: String) -> Result<Void, IOError>` | No (parks) | Writes all UTF-8 bytes of `text`. |
| `writeBytes` | `func writeBytes(_ bytes: [UInt8]) -> Result<Void, IOError>` | No (parks) | Writes the entire byte array at the shared file position. |
| `reader` | `func reader() -> Result<Reader, IOError>` | No (parks) | Creates an independent positional `Reader` starting at offset `0`. |
| `reader(at:)` | `func reader(at: Int) -> Result<Reader, IOError>` | No (parks) | The same, starting at this byte. Past the end it reads nothing. |
| `size` | `func size() -> Result<Int, IOError>` | No (parks) | The size of a regular file in bytes at this moment. Otherwise `.unsupported`. |
| `use` | `func use<T>(_ body: (File) -> T) -> T` | No | Closes the file and all readers when the block ends. |
| `close` | `func close() -> Void` | **Yes** | Closes the underlying file descriptor immediately (idempotent). |

### `io.SharedFile`

A file that is open for reading and has no position. Hand it to any number of
tasks, and let each make [a reader of its own](../files-and-networking.md#one-file-for-several-tasks).
It has no `close()` or `use`.

| Member | Signature | Safe in `onExit` | Description |
| :--- | :--- | :---: | :--- |
| `SharedFile.open` | `static func open(_ path: String) -> Result<SharedFile, IOError>` | No (parks) | Opens an existing regular file for reading. Anything else is `.unsupported`. |
| `reader(at:)` | `func reader(at: Int) -> Result<Reader, IOError>` | No (parks) | Creates a reader that starts at this byte. Past the end it reads nothing. |
| `size` | `func size() -> Result<Int, IOError>` | No (parks) | The size in bytes at this moment. |
| `metadata` | `func metadata() -> Result<fs.Metadata, IOError>` | No (parks) | The size, permissions and time of the last change of the open file. |

If the name comes from somebody else, open the file with
[`openFile`](fs-and-process.md#writing-below-a-directory) of an `fs.Root`. The type
belongs to `fs`, and `io.SharedFile` is another name for it.

### `io.RandomAccess`

`reader(at:)` and `size()` are the trait `io.RandomAccess`. `File`, `SharedFile` and
`io.MemoryFile` have it. A `MemoryFile` holds bytes that are in memory already, and
makes no copy of them. Take the trait in a function that jumps to a place, and it works with
all three:

```finch
import fs
import io
import tempfile

func ending<F: io.RandomAccess>(_ file: F, _ count: Int) -> Result<[UInt8], IOError> {
    (file.reader(at: file.size()? - count)?).read(count)
}

func main() -> Result<Void, fs.FsError> {
    let memory = io.MemoryFile(bytes: "robin".utf8.toArray())
    precondition(ending(memory, 2) == .ok("in".utf8.toArray()))
    return tempfile.withTempFile { sample in
        sample.writeString("finch")?
        precondition(io.withFile(sample.path()) { file in ending(file, 2) } == .ok("ch".utf8.toArray()))
        return .ok(())
    }
}
```

Every reader has a position of its own and stays on one task. Each task that has the file
can make one, so many tasks read a `SharedFile` or a `MemoryFile` at once. The reader keeps
the file open. If you write such a type, name its reader with the associated type `Part`,
which is any `ByteReader`.

### `io.Reader`

| Method | Signature | Safe in `onExit` | Description |
| :--- | :--- | :---: | :--- |
| `readLine` | `func readLine() -> Result<String, IOError>` | No (parks) | Reads at this reader's own offset. Like `File.readLine()`, it can return `.ok("")` for a blank line or the end of the file. |
| `read` | `func read(_ maxBytes: Int) -> Result<[UInt8], IOError>` | No (parks) | `ByteReader` access. Rejects nonpositive sizes. |
| `readBytes` | `func readBytes(maxBytes: Int) -> Result<[UInt8], IOError>` | No (parks) | Reads up to `maxBytes` bytes at this reader's independent offset. |

```finch
import io

func readHeader(_ path: String) -> Result<String, IOError> {
    io.withReader(path) { input in input.readLine() }
}
```

---

## Copying bytes with a limit

Suppose a download may contain five bytes. Stopping after five would
silently accept a longer file. `io.limitReader` asks for one more byte
when it reaches the limit. EOF means success. Any extra byte returns
`.limitExceeded` and never reaches the writer.

```finch
import fs
import io
import path
import tempfile

func copyUpTo(_ source: String, to destination: String, limit: Int) -> Result<Int, IOError> {
    return io.withReader(source) { input in
        let limited = io.limitReader(input, maxBytes: limit)
        return io.withWriter(destination, mode: .atomicReplace) { output in
            io.pumpBytes(from: limited, to: output)
        }
    }
}

func main() -> Result<Void, fs.FsError> {
    return tempfile.withTempDir { dir in
        let source = path.join(dir.path(), "new")
        let destination = path.join(dir.path(), "current")
        fs.writeString(source, "Finch")?
        fs.writeString(destination, "Old")?

        let short = copyUpTo(source, to: destination, limit: 4)
        precondition(short == .err(.limitExceeded))
        precondition(fs.readString(destination)? == "Old")

        let exact = copyUpTo(source, to: destination, limit: 5)
        precondition(exact == .ok(5))
        precondition(fs.readString(destination)? == "Finch")
        return .ok(())
    }
}
```

Run this example with `finch run examples/scoped_copy.finch`. The two
calls differ by one byte. The first leaves the old file intact, and
the second publishes a complete replacement.

- `io.ByteReader.read(_ maxBytes: Int)` returns `Result<[UInt8], IOError>`.
  Request a positive size. Short reads are ordinary data. An empty
  successful read is the end of the stream.
- `io.ByteWriter.writeAll(_ chunk: [UInt8])` returns `Result<Void, IOError>`.
  Success means the sink accepted the entire chunk.
- `io.pumpBytes(from:to:)` asks for up to 16 KiB per read. It waits
  for each write before reading again and returns the byte count or
  the first error. The owner is responsible for flushing and closing.
- `io.teeWriter(first, second)` writes each chunk to both sinks in order.
  If the second fails, the first may already contain that chunk.
- `io.limitReader(source, maxBytes: n)` rejects a negative limit on the
  first read, before reading the source. A zero limit accepts only
  an empty stream.

One-way sources and sinks include `io.Reader`, `io.FileWriter`, `io.MemoryPipe`,
`bytes.ByteReader` and `bytes.ByteWriter`. An `io.Socket` or a `File` is both. This
lets an in-memory test use the same pump as a socket or file.

```finch
import bytes
import io

func main() {
    let input = bytes.ByteReader.fromBytes("abc".utf8.toArray())
    let a = bytes.ByteWriter.empty()
    let b = bytes.ByteWriter.empty()
    let count = io.pumpBytes(from: input, to: io.teeWriter(a, b))
    precondition(count == .ok(3))
    precondition(a.toBytes() == b.toBytes())
}
```

### Links and lines

Two more traits build on these. A link joins two sides, and a reader of lines keeps
what it has read too far.

| Trait | What it adds | Who has it |
| --- | --- | --- |
| `io.ByteStream` | `finish()` and `close()` to a reader and writer | `Socket`, `SocketTransport`, `MemoryDuplexTransport`, `connections.WireStream`, `tls.TlsStream`, `tls.TlsConnection` |
| `io.BufferedByteReader` | `readExact(_:)` and `readLine()` to a reader | The same, without `Socket` and `TlsConnection` |
| `io.ByteTransport` | Nothing. It is both of them together. | Every type that has both. You never implement it. |

**Ask for what you use.** A function that reads one line and answers needs a reader of
lines and a writer, and no link:

```finch
import io

func greet<T: io.BufferedByteReader & io.ByteWriter>(_ peer: T) -> Result<Void, IOError> {
    let name = peer.readLine()?
    return peer.writeAll(f"Hello, {name}\n".utf8.toArray())
}

func main() -> Result<Void, IOError> {
    let (client, server) = io.MemoryDuplexTransport.pair()
    client.writeAll("Robin\n".utf8.toArray())?
    greet(server)?
    precondition(client.readLine() == .ok("Hello, Robin"))
    return .ok(())
}
```

**Reject** a function that asks for less than it uses:

```finch,compile_fail
import io

func greet<T: io.ByteReader & io.ByteWriter>(_ peer: T) -> Result<String, IOError> {
    peer.readLine()
}
```

For a link of your own, implement `ByteReader`, `ByteWriter` and `ByteStream`. If it cannot
end one direction, `finish` returns `.err(.unsupported)`. `connections.WireStream.wrap(link)`
adds the lines, and a TLS client can start on any link. No link has a buffer
for its output, so there is no `flush`.

### Opening and publishing files

`io.withReader(path) { input in … }` opens the file read-only at offset
zero. `io.withWriter(path, mode: mode) { output in … }` closes the
destination after the callback. Each returns the callback's result or
an I/O error. Retained handles report `.closed` after the scope ends.

| Mode | When the name becomes visible | On failure |
| --- | --- | --- |
| `.createNew` (default) | Immediately, if the name is free | An existing file is preserved. A new file may have a partial write. |
| `.truncate` | Immediately, replacing the old contents | The file may hold a prefix. |
| `.append` | Each write goes to the end | Earlier writes remain. |
| `.atomicReplace` | After the callback and close both succeed | The old file remains intact. |

A failed write prevents publication even if the body catches the error.
Discarding a staged file reports any failure to close or remove it. If
both the body and cleanup fail, `io.withWriter` keeps both explanations
in the returned `.other` message.

Atomic publication gives readers a consistent file. It makes no promise
about surviving power loss. For untrusted relative names, open an
[`fs.Root`](fs-and-process.md#writing-below-a-directory) and call
`io.withWriter(root, name: name, createParents: true) { … }`. This
overload stages the output and requires a fresh destination unless
you pass `replace: true`.

**Reject** two `par let` calls that capture the same `io.FileWriter`.
The writer has task-local state. Share the directory handle and let
each child open its own file.

---

## Non-Blocking TCP Networking (`Listener` & `Socket`)

`Listener` and `Socket` are **`Send` runtime handles** backed by non-blocking sockets registered with the platform poller. Because `Socket` is `Send`, one connection can be shared across two green threads for **full-duplex** concurrent reading and writing (for example, via `par let`). A socket sends each write at once (`TCP_NODELAY`), so join small parts into one array before writing them.

A connection can stay silent for as long as both machines exist. After 15
silent seconds the system asks the other machine for a sign of life. If nine
questions in a row, 15 seconds apart, get no answer, the connection ends and
a waiting read returns an error. So a peer that lost its power or its network
holds a reader for about two and a half minutes, not forever. This says
nothing about a program that hangs on a working machine. Use a time limit for
that.

### `io.Listener`

| Member | Signature | Safe in `onExit` | Description |
| :--- | :--- | :---: | :--- |
| `Listener.bind` | `static func bind(_ address: String) -> Result<Listener, IOError>` | No (parks) | Binds a TCP listener (e.g. `"127.0.0.1:8080"` or `"127.0.0.1:0"` for an ephemeral port). |
| `Listener.bind` | `static func bind(address: SocketAddress) -> Result<Listener, IOError>` | No | Binds a numeric IPv4 or IPv6 endpoint. |
| `accept` | `func accept() -> Result<Socket, IOError>` | No (parks) | Suspends until an incoming connection arrives and returns its `Socket`. [Waits while descriptors are short](../files-and-networking.md#building-a-multi-client-tcp-server). |
| `localPort` | `func localPort() -> Int` | **Yes** | Returns the bound local TCP port (useful after binding port `0`). |
| `localAddress` | `func localAddress() -> Result<SocketAddress, IOError>` | No | Returns the bound address and port. |
| `connections` | `func connections() -> Stream<Socket>` | Yes | Returns a lazy `Stream<Socket>` of accepted connections (composable with `.parEach(limit:)`). |
| `use` | `func use<T>(_ body: (Listener) -> T) -> T` | No | Stops accepting new connections after the block. Existing clients stay connected. |
| `close` | `func close() -> Void` | **Yes** | Closes the listening socket (idempotent). |

### `io.Socket`

| Member | Signature | Safe in `onExit` | Description |
| :--- | :--- | :---: | :--- |
| `Socket.connect` | `static func connect(_ address: String) -> Result<Socket, IOError>` | No (parks) | Connects to a checked host and port, including `"[::1]:443"`. |
| `Socket.connect` | `static func connect(address: SocketAddress) -> Result<Socket, IOError>` | No | Connects to a numeric peer without name lookup. |
| `Socket.connect` | `static func connect(host: String, port: Int, timeout: time.Duration) -> Result<Socket, IOError>` | No | Uses one monotonic deadline across lookup and connection attempts. |
| `peerAddress` | `func peerAddress() -> Result<SocketAddress, IOError>` | No | Returns the selected peer address and port. |
| `peerEndpoint` | `func peerEndpoint() -> Result<String, IOError>` | No | Returns the numeric endpoint as text. |
| `read` | `func read(maxBytes: Int) -> Result<[UInt8], IOError>` | No (parks) | Reads up to `maxBytes` raw bytes (empty array on clean peer EOF). |
| `readByte` | `func readByte() -> Result<Int, IOError>` | No (parks) | Reads one byte (`0...255`). Returns `.err(.closed)` when the peer ends the stream. |
| `readLine` | `func readLine() -> Result<String, IOError>` | No (parks) | Reads UTF-8 text without the LF or CRLF terminator. Returns a final unterminated line if present, then `.err(.closed)`. See [the limits](#lines-that-are-late-or-too-long). |
| `writeAll` | `func writeAll(_ text: String) -> Result<Void, IOError>` | No (parks) | Writes all UTF-8 bytes of `text`, suspending as needed on socket backpressure. |
| `writeBytes` | `func writeBytes(_ bytes: [UInt8]) -> Result<Void, IOError>` | No (parks) | Writes the entire byte array, waiting for the socket to accept more bytes as needed. |
| `finish` | `func finish() -> Result<Void, IOError>` | No (parks) | Tells the peer that no more data follows. [Reading goes on](#ending-one-direction). |
| `use` | `func use<T>(_ body: (Socket) -> T) -> T` | No | Closes the connection for every alias at block exit. |
| `close` | `func close() -> Void` | **Yes** | Closes the socket descriptor immediately (idempotent). |

See [IP addresses and DNS](ip-and-dns.md) for endpoint validation, address
selection and timeouts. Aliases share the descriptor. Closing one closes
the descriptor for every alias. The final reference also releases the
native wrapper.

Each call to `readLine()` takes one turn in the socket's read queue.
It stops at the first LF, including when more data has already arrived.
An alias can immediately read the following bytes. A writer can make
progress while a reader waits.

`read(maxBytes:)` returns a chunk. The limit is an upper bound. A large
limit does not preallocate that much memory or ask the socket to wait
until it has that many bytes. To receive a full message, use a loop or
the exact-read operation on a byte transport.

### A blank line and the end of a connection

Here the client sends a blank line and the word `last`, then closes its
end of the connection without sending another newline. The server can
still read both lines. Once it has consumed the remaining bytes, a
bounded byte read returns an empty array. The single-byte and line
readers report `.closed`.

```finch
import io

func main() -> Result<Void, IOError> {
    return io.withListener("127.0.0.1:0") { listener in
        let address = f"127.0.0.1:{listener.localPort()}"
        par let server = listener.accept()?
        par let client = io.Socket.connect(address)?
        client.use { socket in socket.writeAll("\r\nlast") }?
        precondition(server.readLine() == .ok(""))
        precondition(server.readLine() == .ok("last"))
        precondition(server.read(maxBytes: 4) == .ok([]))
        precondition(server.readByte() == .err(.closed))
        precondition(server.readLine() == .err(.closed))
        return .ok(())
    }
}
```

### Lines that are late or too long

A time limit can expire after a part of a line has arrived. That part is
not lost. It stays with the socket, and the next `read`, `readByte` or
`readLine` on any alias starts with it.

```finch
import io
import tasks
import time

func main() -> Result<Void, IOError> {
    io.withListener("127.0.0.1:0") { listener in
        par let accepted = listener.accept()
        let sender = io.Socket.connect(f"127.0.0.1:{listener.localPort()}")?
        let receiver = accepted?
        sender.writeAll("half a ")?
        let early = tasks.withTimeout(time.Duration.milliseconds(20)) { receiver.readLine() }
        precondition(early.isErr)
        sender.writeAll("line\n")?
        precondition(receiver.readLine() == .ok("half a line"))
        return .ok(())
    }
}
```

A line can hold up to 1 MiB of text. A longer one returns
`.err(.limitExceeded)`, so a peer that never sends a newline cannot fill
the memory. Its bytes also stay. Take them with `read`, or close the
connection. Another `readLine` returns the same error.

`File.readLine`, `Reader.readLine` and the
[byte transports](tls-and-http.md#reading-a-line-without-losing-its-bytes)
follow the same rule. A file then keeps its position at the start of the line.

### Ending one direction

TCP ends each direction by itself. `socket.finish()` tells the peer that
no more data follows, after the writes that are still waiting. The peer
reads the end of the stream and can then answer. Later writes return
`.err(.closed)`, and the connection stays open until `close`.

```finch
import io

func countBytes(_ listener: Listener) -> Result<Void, IOError> {
    (listener.accept()?).use { socket in
        var size = 0
        while true {
            let part = socket.read(maxBytes: 4096)?
            if part.isEmpty { return socket.writeAll(f"{size} bytes") }
            size += part.count
        }
        return .ok(())
    }
}

func main() -> Result<Void, IOError> {
    io.withListener("127.0.0.1:0") { listener in
        par let served = countBytes(listener)
        let answer = io.withConnection(f"127.0.0.1:{listener.localPort()}") { client in
            client.writeAll("one question")?
            client.finish()?
            return client.readLine()
        }
        served?
        precondition(answer == .ok("12 bytes"))
        return .ok(())
    }
}
```

Every [`io.ByteStream`](#links-and-lines) has `finish`. Over TLS it sends the closing
alert. A TLS 1.2 peer may stop its answer when it reads that.

`connections.relayWire(a, b)` passes the end of each direction on. If one
side has ended and the other sends nothing for 10 minutes, the relay closes
both. Set another time with `silence`. The SOCKS5 and `CONNECT` proxies
use this relay.

### A local echo server and client

```finch
import io

func acceptAndEcho(_ listener: Listener) -> Result<String, IOError> {
    let conn = listener.accept()?
    let line = conn.readLine()?
    conn.writeAll("echo: " + line + "\n")?
    return .ok(line)
}

func sendHello(port: Int) -> Result<String, IOError> {
    io.withConnection(f"127.0.0.1:{port}") { client in
        io.sendAndReceiveLine(client, line: "hello")
    }
}

func echoServer() -> Result<String, IOError> {
    io.withListener("127.0.0.1:0") { listener in
        let port = listener.localPort()
        par let serverReply = acceptAndEcho(listener)
        par let clientReply = sendHello(port: port)
        let _ = serverReply?
        return clientReply
    }
}

func main() {
    precondition(echoServer() == .ok("echo: hello"))
}
```

---

## UDP datagrams

`io.UdpSocket` is a shareable, nonblocking datagram socket. Use a
numeric [`SocketAddress`](ip-and-dns.md#numeric-addresses-and-networks)
or a string such as `"127.0.0.1:9000"` or `"[::1]:9000"`. To choose
an address for a hostname, resolve it with `dns.lookup` first.

| Operation | What it does |
| --- | --- |
| `UdpSocket.bind(_:)` or `bind(address:)` | Receive from any peer. A local port of zero requests a free port. |
| `UdpSocket.connect(_:)` or `connect(address:)` | Select a fixed peer on a nonzero port. The kernel filters packets from other sources. |
| `buffers:` on `bind`, `connect` and `withUdpSocket` | [Choose how much can wait](#room-for-waiting-packets) in the system. |
| `receiveBufferSize()`, `sendBufferSize()` | Read how many bytes can wait. |
| `droppedPackets()` | Count the packets that the system dropped at this socket. `nil` on macOS. |
| `localAddress()` | Read the bound endpoint, including the actual port. |
| `peerAddress()` | Read the fixed peer of a connected socket. A bound socket returns an error. |
| `send(_:to:)` | Send one packet from a bound socket to a numeric address. |
| `send(_:)` | Send one packet on a connected socket. You cannot override the peer with `to:`. |
| `receive(maxBytes:)` | Wait for one `Datagram` with `bytes: [UInt8]` and `source: SocketAddress`. The default limit is 65,535 bytes. |
| `receive(upTo:)` | Wait for a packet and [take the ones that wait behind it](#many-packets-at-once), at most 64. |
| `close()` | Close all aliases. Pending receivers wake with `.closed`. Repeated calls are harmless. |

An empty packet is a message. There is no end-of-stream marker. If the
payload exceeds the limit, Finch consumes that packet and returns
`.err(.limitExceeded)`. The next read starts at the next packet. A
negative limit fails before reading anything. The network or operating
system may impose a smaller limit on a send.

```finch
import io
import tasks
import time

func main() {
    let result = tasks.withTimeout(time.Duration.seconds(2)) { () -> Result<Bool, IOError> in
        return io.withUdpSocket("127.0.0.1:0") { socket in
            let here = socket.localAddress()?
            socket.send([1, 2, 3], to: here)?
            let oversized = socket.receive(maxBytes: 2)
            precondition(oversized == .err(.limitExceeded))
            socket.send([], to: here)?
            let packet = socket.receive(maxBytes: 0)?
            return .ok(packet.bytes.isEmpty && packet.source == here)
        }
    }
    precondition(result == .ok(true))
}
```

A read and a write can proceed at the same time. Two readers take
turns, each receiving its own packet. Cancelling a waiting reader lets
another reader proceed. Tasks that share a socket do not wait for each
other when they send. A send waits only while the system has no room for
another packet, and the packets of one task leave in order.
`withUdpSocket` closes the socket when its block exits, including on error
or cancellation. If you already have a bound or connected socket,
`socket.use { peer in … }` does the same. See the
[UDP echo example](../files-and-networking.md#sending-a-udp-datagram)
for a client and a server.

### Many packets at once

`receive()` takes one packet from the system in each call. When packets
arrive faster than that, take those that already wait together with
`receive(upTo:)`. Hand them to another task, so that the reading task is soon
back at the socket:

```finch
import io
import iter

func main() -> Result<Void, IOError> {
    io.withUdpSocket("127.0.0.1:0") { server in
        let sender = io.UdpSocket.connect(address: server.localAddress()?)?
        for number in 0..<100 { sender.send([UInt8(number)])? }

        // A task of its own reads up to 4 batches ahead and then waits.
        let batches = iter.unfold(initial: server) { socket in
            match socket.receive(upTo: 64) {
                case let .ok(packets) => .some((packets, socket))
                case .err(_) => nil
            }
        }.buffer(capacity: 4)

        var seen = 0
        for packets in batches {
            for packet in packets {
                precondition(packet.bytes == [UInt8(seen)])
                seen += 1
            }
            if seen == 100 { break }
        }
        return .ok(())
    }
}
```

The call waits only until there is one packet. It returns that packet and
those behind it, in the order in which they arrived, and never waits to fill
the batch. A batch has at most 64 packets, also if you ask for more. Zero or
a negative number is an error. On Linux a batch takes one system call. macOS
has no such call, so Finch reads the packets there one by one.

No packet is cut off, whatever its size, so a batch can hold up to 4 MiB. Each
packet has its own memory of the size that it needs. If you keep one, the rest
of the batch is still released. On Linux each thread that reads batches also
keeps room for them. This room uses about 128 KiB for small packets and grows
to at most 4 MiB when large ones arrive.

If the system reports an error after some packets, you get the packets, and
the next call returns the error. Several tasks can read batches and single
packets from the same socket. Each packet goes to one of them.

A cancelled call leaves its packets for the next reader. `tasks.withTimeout`
needs more care: it drops the result of its block if the time runs out while
the block returns. To lose no packet, store the batch in a variable outside
the block, as soon as you have it.

### Room for waiting packets

Packets that arrive while your program is busy wait in the receive buffer
of the socket. When it is full, the system drops the rest and tells
nobody. The sender does not notice either.

Every socket asks for a receive buffer of 4 MiB, which holds about 3,600
packets of 1,200 bytes. The system uses memory only for packets that
wait. Linux allows just 212,992 bytes unless an administrator raises the
limit, and Finch then takes what it can get. `receiveBufferSize()` says
how much that is.

To choose a size, multiply the rate by the longest pause. A server that
receives 100 megabits a second and can be busy for 200 milliseconds
needs 12,500,000 × 0.2 = 2,500,000 bytes. Name the size if your program
depends on it. Opening the socket then fails if the system gives less:

```finch
import io

func openForCalls(_ local: String) -> Result<io.UdpSocket, IOError> {
    match io.UdpSocket.bind(local, buffers: .receive(2_500_000)) {
        case let .ok(socket) => .ok(socket)
        case let .err(problem) => {
            // Without `buffers:` a socket takes what the system allows.
            print(f"calls may lose packets: {problem}")
            return io.UdpSocket.bind(local)
        }
    }
}

func main() -> Result<Void, IOError> {
    let calls = openForCalls("127.0.0.1:0")?
    return calls.use { socket in
        print(f"room for {socket.receiveBufferSize()?} bytes")
        if let lost = socket.droppedPackets()? {
            print(f"{lost} packets lost so far")
        }
        return .ok(())
    }
}
```

On a Linux system with the usual limit this prints `calls may lose
packets: the system gave 212992 of the 2500000 bytes for the receive
buffer. An administrator can raise net.core.rmem_max`.

| `buffers:` | What the socket gets |
| --- | --- |
| `.standard` | Up to 4 MiB for arriving packets, and the system's usual send buffer. This is the default. |
| `.receive(bytes)` | This much for arriving packets, or an error. It can be less than 4 MiB. |
| `.send(bytes)` | This much for packets that wait to be sent, or an error. |
| `.both(receive: bytes, send: bytes)` | Both sizes, or an error. |

A full send buffer loses nothing, since `send` waits for room. On macOS
its size is also the largest packet that you can send, 9,216 bytes
unless you ask for more. A size of zero, a negative size and one above
2,147,483,647 are errors. Linux raises a very small size to its own
minimum.

The sizes mean the same on both systems: what you ask for is what you
read back. Tools such as `ss` show twice the number on Linux, because the
system adds its bookkeeping for each packet. That bookkeeping does not
depend on the length, so a buffer holds fewer bytes when packets are
small.

An administrator raises the limits like this. The commands last until
the next restart. To keep a setting on Linux, put the line without
`sysctl -w` in a file in `/etc/sysctl.d`.

```sh
sudo sysctl -w net.core.rmem_max=8388608     # Linux, receive
sudo sysctl -w net.core.wmem_max=8388608     # Linux, send
sudo sysctl -w kern.ipc.maxsockbuf=16777216  # macOS, both, 8388608 by default
```

**UDP can always lose packets.** A larger buffer only covers a pause. It
does not help a program that is too slow all the time, and packets also
get lost in the network, where no count on your machine shows them. Let
one task do nothing but receive and hand the packets on, number them if a
gap matters, and send again what must arrive. Log `droppedPackets()` from
time to time: if it grows, the program was too slow or the buffer too
small. macOS counts only for the whole machine, as `dropped due to full
socket buffers` in `netstat -s -p udp`.

The makers of quic-go [recommend about 7 MB](https://quic-go.net/docs/quic/optimizations/)
for a server that receives a lot. Go, Node.js,
Netty and Rust's `socket2` leave the size to the program and give less
without an error, so the program has to read it back. Finch asks for more
than the system default. A size that you name yourself is
a promise, so there less is an error.

## Scoped Resource Helpers

When you have a path or an address, a single call can open, use and
close the resource. If you already have the handle, call `use` on a
`File`, `Listener`, `Socket` or `UdpSocket`. It returns the block's value,
including a `Result` with your own error type, and closes the handle on
return, error or cancellation.

```finch
import io

func main() -> Result<Void, IOError> {
    let server = io.Listener.bind("127.0.0.1:0")?
    let port = server.use { listener in listener.localPort() }
    precondition(port > 0)
    guard case .err(.closed) = server.accept() else {
        return .err(.other("listener still open"))
    }
    return .ok(())
}
```

Use this form only when you're done with **all aliases**. A function
that borrows a socket to write one message can simply call `writeAll`
and let the owner decide when to close the connection.

| Function | Signature | Description |
| :--- | :--- | :--- |
| `withFile` | `pub func withFile<T>(_ path: String, body: (File) -> Result<T, IOError>) -> Result<T, IOError>` | Opens `path`, runs `body(file)`, and always closes `file` on exit. |
| `withReader` | `pub func withReader<T>(_ path: String, body: (Reader) -> Result<T, IOError>) -> Result<T, IOError>` | Opens one read-only cursor. The parent file closes when the block ends. |
| `withListener` | `pub func withListener<T>(_ address: String, body: (Listener) -> Result<T, IOError>) -> Result<T, IOError>` | Binds `address`, runs `body(listener)`, and always closes `listener` on exit. |
| `withConnection` | `pub func withConnection<T>(_ address: String, body: (Socket) -> Result<T, IOError>) -> Result<T, IOError>` | Connects to `address`, runs `body(socket)`, and always closes `socket` on exit. |
| `withUdpSocket` | `pub func withUdpSocket<T>(_ local: String, buffers: UdpBuffers = .standard, body: (UdpSocket) -> Result<T, IOError>) -> Result<T, IOError>` | Binds a local UDP address and closes the socket on exit. |
| `sendAndReceiveLine` | `pub func sendAndReceiveLine(_ socket: Socket, line: String) -> Result<String, IOError>` | Writes `line` to `socket` and reads a single reply line. |

---

## Network Addresses & POSIX Paths

The `io` module also includes host/port validation and POSIX path manipulation.

### `AddrParseError` and `HostPort`

```finch
pub enum AddrParseError: Equatable, Debug {
    case missingSeparator
    case emptyHost
    case invalidHost(String)
    case emptyPort
    case invalidPort(String)
    case portOutOfRange(Int)
}

```

`HostPort` stores a validated `host: String` and `port: Int`. Use the
checked factories below. Decoding applies the same validation. A name
is kept intact for TLS, HTTP authority and remote proxy resolution.
`Display` uses `format()`.

| Member | Signature | Description |
| :--- | :--- | :--- |
| `HostPort.of` | `pub static func of(_ host: String, port: Int) -> Result<HostPort, AddrParseError>` | Validates an unbracketed name or literal and a destination port. |
| `HostPort.parse` | `pub static func parse(_ text: String) -> Result<HostPort, AddrParseError>` | Parses `"host:port"` with valid TCP port `1...65535`. |
| `format` | `pub func format() -> String` | Formats a destination and brackets IPv6 literals. |

### POSIX Path Helpers

Use [`path.parse`](path.md) to get every component at once. The `io` helpers
use the same rules and return `nil` for missing components. One detail
matters when joining a new name. `path.parse("bird.png").ext` includes
the dot. `io.fileExtension("bird.png")` returns `.some("png")`.

```finch
import io

func main() {
    precondition(io.parentDir("/img//bird.png/") == .some("/img"))
    precondition(io.fileStem("...env") == .some("...env"))
    precondition(io.fileExtension("...env").isNone)
    precondition(io.fileExtension(".env.local") == .some("local"))
    precondition(io.fileExtension("draft.").isNone)
}
```

| Function | Signature | Description |
| :--- | :--- | :--- |
| `isAbsolutePath` | `pub func isAbsolutePath(_ value: String) -> Bool` | Checks for a leading slash. |
| `joinPath` | `pub func joinPath(_ base: String, _ component: String) -> String` | An absolute component replaces the base. |
| `fileName` | `pub func fileName(_ value: String) -> String?` | Final path component, or `nil` for an empty path or the root. |
| `fileStem` | `pub func fileStem(_ value: String) -> String?` | Final name without its extension. Leading dots stay in the stem. |
| `fileExtension` | `pub func fileExtension(_ value: String) -> String?` | Extension without the dot. A missing or empty extension gives `nil`. |
| `parentDir` | `pub func parentDir(_ value: String) -> String?` | Enclosing directory with repeated slashes collapsed. A bare name or the root has no parent. |
| `normalizePath` | `pub func normalizePath(_ value: String) -> String` | Collapses repeated slashes, `.` segments and cancellable `..` segments lexically. |
