# Files, TCP and UDP

Finch's `io` module combines straightforward synchronous-looking code with non-blocking OS event multiplexing (`kqueue` on macOS, `io_uring` or `epoll` on Linux). When a green thread calls `listener.connections()`, `listener.accept()`, `socket.readLine()`, or `socket.writeAll(...)`, only that green thread parks — the underlying OS threads keep serving other connections.

Import `io` for files, positional readers, TCP streams and UDP datagrams.
Start with a pair of connected transports in memory. The server reads
the line the client writes, with the newline removed.

```finch
import io

func main() {
    let (client, server) = io.MemoryDuplexTransport.pair()
    precondition(client.writeAll("hello\n".utf8.toArray()).isOk)
    precondition(server.readLine() == .ok("hello"))
    client.close()
    server.close()
}
```

All fallible I/O operations return `Result<T, IOError>`, where `IOError` has five cases.

- `.closed` — the file, socket, or listener was already closed.
- `.notFound` — the requested file path does not exist.
- `.limitExceeded` — the input exceeded a byte limit. A source exactly at the limit can still finish successfully.
- `.unsupported` — the operation is unsupported on this handle or platform.
- `.other(String)` — an OS-level error message (such as connection refused or address in use).

## Reading files and independent `Reader`s

`io.File` is a **task-local class** representing an open file with a shared stream cursor. Always pair `io.File.open(path)` with `scoped { ... } onExit: { file.close() }` so the file descriptor is closed promptly on every exit path:

```finch
import io

func readFirstTwoLines(_ path: String) -> Result<(String, String), IOError> {
    let file = io.File.open(path)?
    return scoped {
        // `alias` and `file` share the same stream offset
        let alias = file
        let first = alias.readLine()?
        let second = file.readLine()?
        return .ok((first, second))
    } onExit: {
        file.close()
    }
}
```

### Independent positional `Reader`s

When you want two independent read positions over the same open file (for example, scanning headers with one cursor while reading body chunks with another), call `file.reader()?` to create a positional `Reader`:

```finch
import io

func compareCursors(_ path: String) -> Result<Bool, IOError> {
    let file = io.File.open(path)?
    return scoped {
        let readerA = file.reader()?
        let readerB = file.reader()?

        let firstA = readerA.readLine()?
        let firstB = readerB.readLine()?
        let chunk = readerB.readBytes(maxBytes: 64)?

        return .ok(firstA == firstB && !chunk.isEmpty)
    } onExit: {
        file.close()
    }
}
```

Each `Reader` starts at offset `0` and tracks its own position independently; copying a `Reader` (`let alias = readerA`) aliases that reader's cursor, just like any other class reference.

## Building a multi-client TCP server

Unlike `io.File`, `io.Listener` and `io.Socket` are `Send`, so you can accept connections in a loop and hand each accepted `Socket` to its own green thread with `scope.spawn` (or `listener.connections().parEach(limit:)`):

```finch,no_run
import io

func handleConnection(_ socket: Socket, handled: Atomic<Int>) {
    let _ = scoped {
        while true {
            guard case let .ok(text) = socket.readLine() else {
                break
            }
            let line = text.trimmed()
            if line.isEmpty || line == "QUIT" {
                let _ = socket.writeAll("BYE\n")
                break
            }
            let _ = socket.writeAll("ECHO: \(line)\n")
        }
        _ = handled.add(1)
    } onExit: {
        socket.close()
    }
}

func serveEcho(maxClients: Int) -> Result<Int, IOError> {
    // Bind port 0 to let the OS choose an available ephemeral port
    let listener = io.Listener.bind("127.0.0.1:0")?
    let handled = Atomic(0)

    return scoped {
        let port = listener.localPort()
        print("Echo server listening on 127.0.0.1:\(port)")

        withScope { scope in
            for _ in 0..<maxClients {
                guard case let .ok(client) = listener.accept() else {
                    break
                }
                scope.spawn {
                    handleConnection(client, handled: handled)
                }
            }
        }

        return .ok(handled.read())
    } onExit: {
        listener.close()
    }
}
```

Look at what `withScope` + `scoped` give this server automatically:

- Every accepted client runs on its own green thread without blocking other clients.
- Each connection's `scoped ... onExit: { socket.close() }` guarantees no socket descriptor leaks on EOF, errors, or cancellation.
- `withScope` drains all active client handlers before `serveEcho` closes the listener and returns.

### Bounded connection concurrency

For long-running servers where you want an upper bound on simultaneous connections without writing a manual accept loop, stream accepted sockets directly with `listener.connections().parEach(limit:)`:

```finch
func serveBounded(_ listener: Listener) {
    listener.connections().parEach(limit: 128) { socket in
        let _ = scoped {
            let _ = socket.writeAll("ok\n")
        } onExit: {
            socket.close()
        }
    }
}
```

## Connecting a client and full-duplex `Socket` sharing

Connect to a TCP endpoint with `io.Socket.connect("host:port")?`.
For explicit time budgets, IPv6 endpoints and numeric peer inspection, see
[IP addresses and DNS](stdlib/ip-and-dns.md). Because `io.Socket` is `Send` and supports concurrent full-duplex I/O, one green thread can read from a socket while another writes to the same socket simultaneously:

```finch
import io

func ping(_ socket: Socket) -> Result<Int, IOError> {
    let reader = socket
    par let replyByte = reader.readByte()?
    socket.writeAll("ping\n")?
    return .ok(replyByte)
}

func runClient(port: Int) -> Result<String, IOError> {
    let client = io.Socket.connect("127.0.0.1:\(port)")?
    return scoped {
        let replyByte = ping(client)?
        client.writeAll("hello finch\n")?
        let response = client.readLine()?
        return .ok("byte=\(replyByte), reply=\(response.trimmed())")
    } onExit: {
        client.close()
    }
}
```

Common `Socket` methods:

| Method | Behavior |
| --- | --- |
| `io.Socket.connect(_ addr: String)` | Opens a non-blocking TCP connection to `"host:port"` |
| `socket.writeAll(_ data: String)` | Writes all UTF-8 bytes, suspending if the kernel buffer is full |
| `socket.readLine()` | Reads up to and including `\n` (or EOF) |
| `socket.readByte()` | Reads a single byte as an `Int` |
| `socket.read(maxBytes: Int)` | Reads up to `maxBytes` bytes |
| `socket.close()` | Idempotent, non-blocking close (safe inside `onExit:`) |

For the full `io` API—including `IOError`, `File`, `Reader`, `HostPort`, POSIX path helpers, and scoped resource helpers (`withFile`, `withListener`, `withConnection`)—see [Non-Blocking I/O & Paths (`io`)](stdlib/io.md).

## Sending a UDP datagram

TCP gives you a stream of bytes. UDP keeps message boundaries. If a
client sends two packets, a server needs two calls to `receive` to read
both. Either packet can arrive first, and either can be lost. Use a
timeout when you need a reply.

In this example the operating system picks a free local port. The client
sets that address as its only peer. The server can receive from many
clients, so each message carries its own return address.

```finch
import io
import tasks

func echo() -> Result<[UInt8], IOError> {
    io.withUdpSocket("127.0.0.1:0") { server in
        let address = server.localAddress()?
        let client = io.UdpSocket.connect(address: address)?
        return scoped {
            client.send("ping".utf8.toArray())?
            let packet = server.receive(maxBytes: 4)?
            server.send(packet.bytes, to: packet.source)?
            let reply = client.receive(maxBytes: 4)?
            return .ok(reply.bytes)
        } onExit: {
            client.close()
        }
    }
}

func main() {
    let reply = tasks.withTimeout(milliseconds: 2000) { echo() }
    precondition(reply == .ok("ping".utf8.toArray()))
}
```

`connect` sets a peer filter without exchanging messages. A successful
`send` means the OS accepted the packet. Only a reply tells this client
that the echo server received it. The timeout covers the entire exchange.

**Reject** `client.send("ping")` because `send` takes bytes. Choose an
encoding such as UTF-8 before sending text.

```finch,compile_fail
import io
func greet(_ client: io.UdpSocket) -> Result<Void, IOError> {
    client.send("ping")
}
```

See [UDP packet limits and cleanup](stdlib/io.md#udp-datagrams) for
empty packets, size limits and cancellation.

Next, [encode and decode JSON](json-and-rust-interop.md).
