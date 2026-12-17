# Non-Blocking I/O & Paths (`io`)

```finch
import io
```

Finch separates **task-local file handles** (`File`, `Reader`) from **thread-safe non-blocking network handles** (`Listener`, `Socket`). Network operations integrate directly with the runtime's `kqueue` event poller so suspended sockets never block OS worker threads. All fallible I/O operations return `Result<T, IOError>`, and `.close()` is audited exit-safe for deterministic cleanup inside `scoped { ... } onExit: { ... }`.

> **Guide:** See [Files and Non-Blocking TCP Networking](../files-and-networking.md) for a walkthrough of TCP servers, clients, and file reading.

---

## `IOError`

```finch
pub enum IOError {
    case closed
    case unsupported
    case notFound
    case other(String)
}
```

- **`Send`**: Derived `Send`.

---

## Files & Positional Readers (`File` & `Reader`)

`File` and `Reader` are **task-local reference-counted resource handles** (not `Send`, backed by runtime `Drop` cleanup). Multiple bindings to the same `File` share its sequential cursor; calling `file.reader()` creates an independent positional `Reader` (using positional `pread` offsets) so separate readers advance independently on the same file.

### `io.File`

| Member | Signature | `onExit` Safe | Description |
| :--- | :--- | :---: | :--- |
| `File.open` | `static func open(_ path: String) -> Result<File, IOError>` | No (parks) | Opens a file at `path` for reading/writing. |
| `readLine` | `func readLine() -> Result<String, IOError>` | No (parks) | Reads the next line from the file's current position. |
| `readAll` | `func readAll() -> Result<String, IOError>` | No (parks) | Reads remaining UTF-8 contents until EOF. |
| `writeAll` | `func writeAll(_ text: String) -> Result<Void, IOError>` | No (parks) | Writes all UTF-8 bytes of `text`. |
| `reader` | `func reader() -> Result<Reader, IOError>` | No (parks) | Creates an independent positional `Reader` starting at offset `0`. |
| `close` | `func close() -> Void` | **Yes** | Closes the underlying file descriptor immediately (idempotent). |

### `io.Reader`

| Method | Signature | `onExit` Safe | Description |
| :--- | :--- | :---: | :--- |
| `readLine` | `func readLine() -> Result<String, IOError>` | No (parks) | Reads the next line at this reader's independent offset. |
| `readBytes` | `func readBytes(maxBytes: Int) -> Result<[UInt8], IOError>` | No (parks) | Reads up to `maxBytes` bytes at this reader's independent offset. |

```finch
import io

func loadText(_ path: String) -> Result<String, IOError> {
    let file = io.File.open(path)?
    return scoped {
        file.readAll()
    } onExit: {
        file.close()
    }
}
```

---

## Non-Blocking TCP Networking (`Listener` & `Socket`)

`Listener` and `Socket` are **`Send` runtime handles** backed by non-blocking sockets registered on the runtime's `kqueue` poller. Because `Socket` is `Send`, one connection can be shared across two green threads for **full-duplex** concurrent reading and writing (for example, via `par let`).

### `io.Listener`

| Member | Signature | `onExit` Safe | Description |
| :--- | :--- | :---: | :--- |
| `Listener.bind` | `static func bind(_ address: String) -> Result<Listener, IOError>` | No (parks) | Binds a TCP listener (e.g. `"127.0.0.1:8080"` or `"127.0.0.1:0"` for an ephemeral port). |
| `accept` | `func accept() -> Result<Socket, IOError>` | No (parks) | Suspends until an incoming connection arrives and returns its `Socket`. |
| `localPort` | `func localPort() -> Int` | **Yes** | Returns the bound local TCP port (useful after binding port `0`). |
| `connections` | `func connections() -> Stream<Socket>` | Yes | Returns a lazy `Stream<Socket>` of accepted connections (composable with `.parEach(limit:)`). |
| `close` | `func close() -> Void` | **Yes** | Closes the listening socket (idempotent). |

### `io.Socket`

| Member | Signature | `onExit` Safe | Description |
| :--- | :--- | :---: | :--- |
| `Socket.connect` | `static func connect(_ address: String) -> Result<Socket, IOError>` | No (parks) | Connects asynchronously to a TCP endpoint (`"host:port"`). |
| `read` | `func read(maxBytes: Int) -> Result<[UInt8], IOError>` | No (parks) | Reads up to `maxBytes` raw bytes (empty array on clean peer EOF). |
| `readByte` | `func readByte() -> Result<Int, IOError>` | No (parks) | Reads a single byte (`0...255`), or `-1` on clean peer EOF. |
| `readLine` | `func readLine() -> Result<String, IOError>` | No (parks) | Reads one line delimited by `\n` (empty string on clean peer EOF). |
| `writeAll` | `func writeAll(_ text: String) -> Result<Void, IOError>` | No (parks) | Writes all UTF-8 bytes of `text`, suspending as needed on socket backpressure. |
| `close` | `func close() -> Void` | **Yes** | Closes the socket descriptor immediately (idempotent). |

### Full-Duplex Server & Client Example

```finch
import io

func echoServer() -> Result<String, IOError> {
    let listener = io.Listener.bind("127.0.0.1:0")?
    return scoped {
        let port = listener.localPort()
        par let serverReply = {
            let conn = listener.accept()?
            return scoped {
                let line = conn.readLine()?
                conn.writeAll("echo: " + line)?
                return .ok(line)
            } onExit: {
                conn.close()
            }
        }()
        par let clientReply = {
            let client = io.Socket.connect("127.0.0.1:\(port)")?
            return scoped {
                client.writeAll("hello\n")?
                return client.readLine()
            } onExit: {
                client.close()
            }
        }()
        let _ = serverReply?
        return clientReply
    } onExit: {
        listener.close()
    }
}
```

---

## Scoped Resource Wrappers (`stdlib/io/io.finch`)

`stdlib/io/io.finch` provides reusable `scoped`-backed resource helpers so callers never forget `.close()`:

| Function | Signature | Description |
| :--- | :--- | :--- |
| `withFile` | `pub func withFile<T>(_ path: String, body: (File) -> Result<T, IOError>) -> Result<T, IOError>` | Opens `path`, runs `body(file)`, and always closes `file` on exit. |
| `withListener` | `pub func withListener<T>(_ address: String, body: (Listener) -> Result<T, IOError>) -> Result<T, IOError>` | Binds `address`, runs `body(listener)`, and always closes `listener` on exit. |
| `withConnection` | `pub func withConnection<T>(_ address: String, body: (Socket) -> Result<T, IOError>) -> Result<T, IOError>` | Connects to `address`, runs `body(socket)`, and always closes `socket` on exit. |
| `sendAndReceiveLine` | `pub func sendAndReceiveLine(_ socket: Socket, line: String) -> Result<String, IOError>` | Writes `line` to `socket` and reads a single reply line. |

---

## Addresses & POSIX Paths (`stdlib/io/path_and_addr.finch`)

`stdlib/io/path_and_addr.finch` provides pure-Finch host/port validation and POSIX path manipulation.

### `AddrParseError` and `HostPort`

```finch
pub enum AddrParseError: Equatable, Debug {
    case missingSeparator
    case emptyHost
    case emptyPort
    case invalidPort(String)
    case portOutOfRange(Int)
}

pub struct HostPort: Equatable, Hashable, Debug, Encode, Decode {
    pub let host: String
    pub let port: Int
}
```

`HostPort` also conforms to `Display` (formatting as `"\(host):\(port)"`).

| Member | Signature | Description |
| :--- | :--- | :--- |
| `HostPort.parse` | `pub static func parse(_ text: String) -> Result<HostPort, AddrParseError>` | Parses `"host:port"` with valid TCP port `1...65535`. |
| `format` | `pub func format() -> String` | Formats as `"\(self.host):\(self.port)"`. |

### POSIX Path Helpers

| Function | Signature | Description |
| :--- | :--- | :--- |
| `isAbsolutePath` | `pub func isAbsolutePath(_ path: String) -> Bool` | `true` when `path` begins with `"/"`. |
| `joinPath` | `pub func joinPath(_ base: String, _ component: String) -> String` | Joins two POSIX path components cleanly (if `component` is absolute, returns `component`). |
| `fileName` | `pub func fileName(_ path: String) -> String?` | Final path component (e.g. `"report.json"`), or `nil` for `"/"` / `""`. |
| `fileStem` | `pub func fileStem(_ path: String) -> String?` | File name without its final extension (e.g. `"report"`). |
| `fileExtension` | `pub func fileExtension(_ path: String) -> String?` | Extension after the final `.` (excluding leading dot files), or `nil`. |
| `parentDir` | `pub func parentDir(_ path: String) -> String?` | Enclosing directory path, or `nil` if none. |
| `normalizePath` | `pub func normalizePath(_ path: String) -> String` | Collapses duplicate `/`, `.` segments, and resolves `..` segments lexically. |
