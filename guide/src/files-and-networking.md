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
}
```

All fallible I/O operations return `Result<T, IOError>`, where `IOError` has five cases.

- `.closed` — the file, socket, or listener was already closed.
- `.notFound` — the requested file path does not exist.
- `.limitExceeded` — the input exceeded a byte limit. A source exactly at the limit can still finish successfully.
- `.unsupported` — the operation is unsupported on this handle or platform.
- `.other(String)` — an OS-level error message (such as connection refused or address in use).

## Reading files and independent readers

To read an entire UTF-8 file, call [`fs.readString(path)`](stdlib/fs-and-process.md).
For a few lines, open it read-only and read just what you need.

```finch
import io
# import fs
# import path
# import tempfile

func readFirstTwoLines(_ path: String) -> Result<(String, String), IOError> {
    let file = io.File.openReadOnly(path)?
    let first = file.readLine()?
    let second = file.readLine()?
    return .ok((first, second))
}
# func main() -> Result<Void, fs.FsError> {
#     return tempfile.withTempDir { dir in
#         let sample = path.join(dir.path(), "sample.txt")
#         fs.writeString(sample, "robin\nfinch\nwren\n")?
#         precondition(readFirstTwoLines(sample) == .ok(("robin", "finch")))
#         return .ok(())
#     }
# }
```

For a file containing `robin`, `finch` and `wren` on separate lines, the
result is `.ok(("robin", "finch"))`. No manual cleanup is needed.
The function returns two strings. Neither keeps the file open.
`File.readLine()` returns an empty string for both a blank line and
end of file. If the distinction matters, read [bytes](stdlib/io.md#ioreader)
and check for an empty byte array. A line over 1 MiB returns
[`.limitExceeded`](stdlib/io.md#lines-that-are-late-or-too-long).

### When does the file close?

For the same choice across sockets, temporary directories, response
bodies and databases, see [Who closes the resource?](stdlib/resource-lifetimes.md).

`io.File` is a task-local class. Automatic reference counting (ARC)
closes the underlying file when its last owner goes away. This works
on an early return through `?` too. An alias, a stored closure that
captures the file, or a reader can keep it open longer. Keeping many
such references alive can exhaust the process's
[file descriptors](#how-many-files-a-program-can-have-open).

If the file should close **when a block finishes**, use `io.withFile`.
The library handles cleanup on success, error and cancellation. For
example, both bindings here read from the same position.

```finch
import io
# import fs
# import path
# import tempfile

func readShared(_ path: String) -> Result<(String, String), IOError> {
    io.withFile(path) { file in
        let alias = file
        let first = alias.readLine()?
        let second = file.readLine()?
        return .ok((first, second))
    }
}
# func main() -> Result<Void, fs.FsError> {
#     return tempfile.withTempDir { dir in
#         let sample = path.join(dir.path(), "sample.txt")
#         fs.writeString(sample, "robin\nfinch\nwren\n")?
#         precondition(readShared(sample) == .ok(("robin", "finch")))
#         return .ok(())
#     }
# }
```

On the same file, `alias` reads `robin` and `file` reads `finch`. At
the end of the block, `withFile` calls `close()`. Every alias and
reader then returns `.err(.closed)` on its next read, even if it still
has buffered bytes. Calling `close()` again is harmless.

If you **already have a file** and own the decision to close it, call
`file.use`. The return value is whatever the block returns. For example,
this function closes the file even if reading the heading fails.

```finch
import io
# import fs
# import path
# import tempfile

func readHeadingAndClose(_ file: File) -> Result<String, IOError> {
    file.use { input in input.readLine() }
}
# func main() -> Result<Void, fs.FsError> {
#     return tempfile.withTempDir { dir in
#         let sample = path.join(dir.path(), "sample.txt")
#         fs.writeString(sample, "robin\nfinch\n")?
#         guard case let .ok(file) = io.File.openReadOnly(sample) else {
#             precondition(false)
#             return .ok(())
#         }
#         precondition(readHeadingAndClose(file) == .ok("robin"))
#         precondition(file.readLine() == .err(.closed))
#         return .ok(())
#     }
# }
```

A helper that only borrows the file should just call `file.readLine()`.
Closing a borrowed file would also close it for the caller.

### Independent positional readers

A call to `file.reader()` creates a new position starting at byte zero.
Two readers can advance independently. Assigning a reader to a second
variable shares that reader's position.

```finch
import io
# import fs
# import path
# import tempfile

func readWithTwoCursors(_ path: String) -> Result<[String], IOError> {
    let file = io.File.openReadOnly(path)?
    let a = file.reader()?
    let b = file.reader()?
    let first = a.readLine()?
    let second = a.readLine()?
    let again = b.readLine()?
    return .ok([first, second, again])
}
# func main() -> Result<Void, fs.FsError> {
#     return tempfile.withTempDir { dir in
#         let sample = path.join(dir.path(), "sample.txt")
#         fs.writeString(sample, "robin\nfinch\nwren\n")?
#         precondition(readWithTwoCursors(sample) == .ok(["robin", "finch", "robin"]))
#         return .ok(())
#     }
# }
```

Now the result is `.ok(["robin", "finch", "robin"])`. Reader `b` still
starts at the first line after `a` has read two.

To read only a part, start at an offset in bytes. `file.size()` gives the
size at this moment:

```finch
import io
# import fs
# import path
# import tempfile

func lastBytes(_ path: String, _ count: Int) -> Result<[UInt8], IOError> {
    let file = io.File.openReadOnly(path)?
    let size = file.size()?
    let start = if size > count { size - count } else { 0 }
    return (file.reader(at: start)?).readBytes(maxBytes: count)
}
# func main() -> Result<Void, fs.FsError> {
#     return tempfile.withTempDir { dir in
#         let sample = path.join(dir.path(), "sample.txt")
#         fs.writeString(sample, "robin\nfinch\n")?
#         precondition(lastBytes(sample, 6) == .ok("finch\n".utf8.toArray()))
#         return .ok(())
#     }
# }
```

An offset past the end reads nothing, and a negative one is an error. One
`readBytes` can return fewer bytes than you asked for, so read a larger part in
a loop until you have it.

For one read-only cursor confined to a block, use
[`io.withReader`](stdlib/io.md#opening-and-publishing-files). To return a
**live** reader, open the file directly. The reader keeps the file alive
after the local `file` binding goes away.

```finch
import io
# import fs
# import path
# import tempfile

func openReader(_ path: String) -> Result<Reader, IOError> {
    let file = io.File.openReadOnly(path)?
    return file.reader()
}
# func main() -> Result<Void, fs.FsError> {
#     return tempfile.withTempDir { dir in
#         let sample = path.join(dir.path(), "sample.txt")
#         fs.writeString(sample, "robin\nfinch\n")?
#         guard case let .ok(reader) = openReader(sample) else {
#             precondition(false)
#             return .ok(())
#         }
#         precondition(reader.readLine() == .ok("robin"))
#         return .ok(())
#     }
# }
```

### One file for several tasks

A `File` and a `Reader` stay on one task, because every read moves their position.
An `io.SharedFile` is an open file without a position, so you can hand it to any
number of tasks. Each one makes a reader of its own:

```finch
import io
# import fs
# import path
# import tempfile

func bothEnds(_ path: String) -> Result<(String, String), IOError> {
    let birds = io.SharedFile.open(path)?
    par let first = (birds.reader(at: 0)?).readLine()?
    par let last = (birds.reader(at: 12)?).readLine()?
    return .ok((first, last))
}
# func main() -> Result<Void, fs.FsError> {
#     return tempfile.withTempDir { dir in
#         let sample = path.join(dir.path(), "sample.txt")
#         fs.writeString(sample, "robin\nfinch\nwren\n")?
#         precondition(bothEnds(sample) == .ok(("robin", "wren")))
#         return .ok(())
#     }
# }
```

The tasks read at the same time and do not wait for each other. **There is nothing
to close.** The file closes when the last owner and the last reader are gone,
also after an error or a cancellation. That is why a `SharedFile` has no `close()`:
one task could take the file away from the others.

**Reject** one reader for two tasks. They would move the same position:

```finch,compile_fail
import io

func bothEnds(_ birds: io.SharedFile) -> Result<(String, String), IOError> {
    let reader = birds.reader(at: 0)?
    par let first = reader.readLine()?
    par let second = reader.readLine()?
    return .ok((first, second))
}
```

Only a regular file can be shared. For a folder, a pipe or a device, `open` returns
`.unsupported`. It does not wait for somebody to write to the pipe.

A file can change while it is open:

| What happens | `size()` | A reader |
| --- | --- | --- |
| The file grows | The new size | Goes on with the new bytes, also after it was at the end |
| It is cut short | The new size | Can return up to 16 KiB that it already holds, then reads nothing. That is not an error |
| Another file gets its name, as with `mode: .atomicReplace` | The size of the old file | Reads the old file |

So if you need all of a part, count the bytes. **A program that keeps a file open
does not see a new version under the same name.** Open the path again for that.

## Building a multi-client TCP server

`io.Listener` and `io.Socket` are `Send`. You can accept connections in a loop and hand each socket to its own green thread with `scope.spawn` or `listener.connections().parEach(limit:)`.

```finch,no_run
import io

func handleConnection(_ connection: Socket, handled: Atomic<Int>) {
    connection.use { socket in
        while true {
            guard case let .ok(text) = socket.readLine() else {
                break
            }
            let line = text.trimmed()
            if line.isEmpty || line == "QUIT" {
                let _ = socket.writeAll("BYE\n")
                break
            }
            let _ = socket.writeAll(f"ECHO: {line}\n")
        }
    }
    _ = handled.add(1)
}

func serveEcho(maxClients: Int) -> Result<Int, IOError> {
    let handled = Atomic(0)
    // Port 0 lets the OS choose an available port.
    return io.withListener("127.0.0.1:0") { listener in
        let port = listener.localPort()
        print(f"Echo server listening on 127.0.0.1:{port}")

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
    }
}
```

The listener owns the accept loop. Each handler owns an accepted socket.

Connections that arrive before `accept` wait in the kernel, as many as the
system allows. macOS allows 128 by default, and further clients can fail or
wait. `sudo sysctl kern.ipc.somaxconn=1024` changes that until the next
restart. On Linux the setting is `net.core.somaxconn`, usually 4096. Set it
before the program opens its listener.

- Every accepted client runs on its own green thread without blocking other clients.
- `connection.use` closes the accepted socket when the handler finishes or is cancelled. A saved alias cannot keep it open.
- `withScope` drains all active client handlers before `io.withListener` closes the listener.

**When a client cannot be accepted.** `accept` waits until it has a
client or the listener is finished:

- A client that has already gone is skipped.
- Without a free descriptor or memory, new clients wait in the system.
  `accept` tries again after 5 ms, then after longer pauses of up to a
  second. Closing the listener or cancelling the task ends the pause.
- After `close` it returns `.err(.closed)`. Any other error means that this
  listener cannot accept again.

`listener.connections()`, `http.Server` and the proxies in `connections`
follow the same rule. The loop over `connections()` ends with the listener.
Call `accept` after it if you need to know why. Limit how many clients you
serve at once, and the program does not run out of descriptors in the first
place.

### Bounded connection concurrency

For long-running servers where you want an upper bound on simultaneous connections without writing a manual accept loop, stream accepted sockets directly with `listener.connections().parEach(limit:)`:

```finch
import io

func serveBounded(_ listener: Listener) {
    listener.connections().parEach(limit: 128) { socket in
        let _ = socket.use { peer in peer.writeAll("ok\n") }
    }
}
```

## How many files a program can have open

Every open file and connection takes one of the descriptors that the system
allows a process. Many systems set two limits. The soft limit counts, and a
process may raise its own up to the hard limit. Shells often start programs
with a soft limit of 256 on macOS or 1024 on Linux, because of old programs that
use the system call `select`.

A Finch program raises its soft limit once, when it starts. The new value is one
below the lowest of these:

- the hard limit
- on macOS, the system's limit for one process, `kern.maxfilesperproc`
- 1,048,576, because some libraries try every number up to the limit

If the soft limit is already that high, or the system refuses, it stays as it is.
To keep a program below a certain number, set the hard limit. In a shell,
`ulimit -n 256` sets both limits and `ulimit -Sn 256` only the soft one.

Programs that you start with `process` [get the old soft limit back](stdlib/process.md#open-files-in-a-child).

**Libraries that use `select`.** That call works only with descriptors below 1024.
Finch itself doesn't use it. On macOS, the system's libcurl does, and with it the
standard HTTP client. It can't connect while the first 1024 descriptors are
taken, and the request fails with a message such as `Couldn't connect to server`.
A program that keeps that many files or connections open can send its requests with
[`http.GreenHttp1Transport`](stdlib/tls-and-http.md) instead. The libcurl and SQLite
of current Linux systems, SQLite on macOS and Finch's own TLS don't have this
problem. Check any [C library that you add](rust-ffi.md#before-wrapping-a-larger-library).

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
    io.withConnection(f"127.0.0.1:{port}") { client in
        let replyByte = ping(client)?
        client.writeAll("hello finch\n")?
        let response = client.readLine()?
        return .ok(f"byte={replyByte}, reply={response}")
    }
}
```

Common `Socket` methods:

| Method | Behavior |
| --- | --- |
| `io.Socket.connect(_ addr: String)` | Opens a non-blocking TCP connection to `"host:port"` |
| `socket.writeAll(_ data: String)` | Writes all UTF-8 bytes, suspending if the kernel buffer is full |
| `socket.readLine()` | Returns the next line without LF or CRLF, then `.err(.closed)` at EOF. Up to 1 MiB |
| `socket.readByte()` | Reads a single byte as an `Int` |
| `socket.read(maxBytes: Int)` | Reads up to `maxBytes` bytes |
| `socket.use { peer in … }` | Run the block and close the connection, even if the block returns early. |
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
import time

func echo() -> Result<[UInt8], IOError> {
    io.withUdpSocket("127.0.0.1:0") { server in
        let address = server.localAddress()?
        let client = io.UdpSocket.connect(address: address)?
        client.send("ping".utf8.toArray())?
        let packet = server.receive(maxBytes: 4)?
        server.send(packet.bytes, to: packet.source)?
        let reply = client.receive(maxBytes: 4)?
        return .ok(reply.bytes)
    }
}

func main() {
    let reply = tasks.withTimeout(time.Duration.seconds(2)) { echo() }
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

The system also drops packets when a program is too busy to read them.
A socket has room for 4 MiB of waiting packets, or for less if the system
does not allow that. See [Room for waiting packets](stdlib/io.md#room-for-waiting-packets)
to choose a size and to count what was lost, and
[UDP packet limits and cleanup](stdlib/io.md#udp-datagrams) for empty
packets, size limits and cancellation.

Next, [encode and decode JSON](json-and-rust-interop.md).
