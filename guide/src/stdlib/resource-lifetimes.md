# Who closes the resource?

**Start with the operation you want.** `fs.readString(path)` opens and
closes a file for you. To read a few lines, open a file and return the
lines. Use `.use { ... }` when the handle must close at a specific point,
even if another part of the program has a reference.

| What you need | What to write |
| --- | --- |
| Just the result | Call `fs.readString`, `http.get` or `process.run`. |
| A local handle or one to return | Open it directly. The last owner releases the resource. |
| A handle only for one block | Use `io.withReader(path) { ... }` or `file.use { ... }` if you already opened it. |
| Many rows, one at a time | Use `withRows` on the database or pool. The statement ends with the block. |
| Several changes that succeed together | Use a staged write or `sql.withTransaction`. Check the returned `Result`. |
| A cleanup rule of your own | Put [`scoped`](../actors-locks-and-cleanup.md) inside a helper that knows the rule. |

## A local file

This helper returns two strings. On either read error, `?` exits the
function. The last local file reference goes away on both paths.

```finch
import io
# import fs
# import tempfile

func readFirstTwoLines(_ path: String) -> Result<(String, String), IOError> {
    let file = io.File.openReadOnly(path)?
    let first = file.readLine()?
    let second = file.readLine()?
    return .ok((first, second))
}
# func main() -> Result<Void, fs.FsError> {
#     tempfile.withTempFile { sample in
#         sample.writeString("wren\nfinch\n")?
#         guard case let .ok((first, second)) = readFirstTwoLines(sample.path()) else {
#             precondition(false)
#             return .ok(())
#         }
#         precondition(first == "wren" && second == "finch")
#         return .ok(())
#     }
# }
```

Returning a `Reader` instead would keep the file open. Each reader has
its own position. The readers and the original `File` share a descriptor.
Saving thousands of readers can exhaust the process's file descriptors.

## A handle with another owner

Here the caller keeps a second reference. `use` closes the underlying
file before giving back the block's result. An early error or task
cancellation closes it too.

```finch
import io

func main() -> Result<Void, IOError> {
    let file = io.File.openReadOnly("/dev/null")?
    let alias = file
    let contents = file.use { input in input.readAll() }?
    precondition(contents.isEmpty)
    precondition(alias.readAll() == .err(.closed))
    return .ok(())
}
```

Use this form when **you own the decision to close**. A function that
borrows a file for one read should leave it open for the next caller.

## A write that can fail at the end

Writing the last byte and making a file visible are separate steps.
Here the old report survives a failure after the write.

```finch
import fs

func main() -> Result<Void, fs.FsError> {
    let files = fs.MemFs.withFiles([("/report", "approved")])?
    let root = files.openRoot("/")?
    let pending = root.stageFile("report", replace: true)?
    let result: Result<Void, fs.FsError> = pending.use { output in
        output.write("draft".utf8.toArray())?
        return .err(.invalidInput("missing signature"))
    }
    precondition(result == .err(.invalidInput("missing signature")))
    precondition(root.readString("report") == .ok("approved"))
    return .ok(())
}
```

Returning `.ok(())` asks the library to publish the staged file. A
failure at that step reaches the caller. Cancellation abandons unfinished
work. A write that already reached its destination cannot be undone by
closing the handle. Choose `.atomicReplace` when replacing an existing
file. Direct creation, truncation and append can leave partial output.

## Standard library resource audit

### Files, processes and archives

| Resource | Usual call | What happens at the end |
| --- | --- | --- |
| [`File` and `Reader`](io.md) | `io.withFile`, `io.withReader` or `file.use` | All aliases close together. With a direct open, the last file or reader releases the descriptor. |
| [`io.SharedFile`](io.md#iosharedfile) | `io.SharedFile.open` or `root.openFile` | The last file or reader releases the descriptor. No task can close it for the others. |
| [`fs.Root`](fs-and-process.md) | `fs.openRoot` and `root.readChunks` | The root retains its directory handle. Each chunked read manages its own input. |
| `fs.PendingFile` and `fs.PendingDirectory` | `io.withWriter` or `pending.use` | Successful staged writes publish. Failure discards the stage. Cancellation schedules cleanup. Use `finish` or `discard` yourself only to choose a different end point. |
| `tempfile.TempFile` and `tempfile.TempDir` | `withTempFile`, `withTempDir` or `.use` | Automatic removal is best effort. Call `cleanup()` to inspect a deletion error. `persist(to:)` or `keep()` cancels removal. |
| `watch.Subscription` | Iterate the watch stream, call `watch.withSubscription` or use `subscription.use` | The traversal or block closes the registration. A directly owned subscription also has final cleanup. |
| [`process.Child`](process.md) | `process.run`, `process.pipeline`, `process.withChild` or `child.use` | The block finishes reaping on return. Cancellation requests termination and hands reaping to the process owner. Closing stdin tells the child there is no more input. |
| [`compress.GzipWriter`, `tar.TarWriter` and `zip.ZipWriter`](archives.md) | `writer.use` | Success writes the trailer or directory and reports any error. Failure abandons the writer. The caller still owns the destination. |
| Archive readers and extraction | Read through the end for validation. Use `archive.extract` for a directory. | Extraction manages its stage. Stopping a read early can skip trailer validation. A `zip.ZipReader` borrows its file and never closes it. |

### Network connections and databases

| Resource | Usual call | What happens at the end |
| --- | --- | --- |
| [`Listener`, `Socket` and `UdpSocket`](io.md) | `io.withListener`, `io.withConnection`, `io.withUdpSocket` or `.use` | Closing wakes pending operations. An accepted socket has its own lifetime. A DNS lookup manages the connections it opens. |
| `io.SocketTransport` and `io.MemoryDuplexTransport` | `transport.use` | The socket closes or the peer drains queued bytes and sees end of stream. Put recording and buffering adapters inside the owner's block. |
| [`tls.TlsSession` and `tls.TlsStream`](tls-and-http.md) | `session.use` or `stream.use` | A stream attempts a closing alert on return. Cancellation releases the session and closes a directly wrapped socket. Call `shutdown()` explicitly to inspect an alert error. |
| `tls.SocketLink` | `link.use` | The link sends a closing alert if it uses TLS, then closes its socket. Cancellation closes the socket without writing. |
| `tls.TlsConnection` | `connection.use`, or the database or Redis pool that opened it | The connection sends a closing alert on return and ends without writing on cancellation. The link underneath belongs to its caller. |
| `http.ResponseStream` | `client.withResponseBody` or `response.use` | Consume as much as needed. The reader cannot escape. The response discards unread bytes and closes its socket. |
| [HTTP file transfers](tls-and-http.md#sending-and-receiving-files) | `http.uploadFile`, `client.upload` or `http.download` | Each call closes its files. A complete download replaces the destination after the last successful write. |
| `http.Server` | `server.serve` with a stop signal | The server owns its listener and drains its workers. A helper such as `serveOnce` borrows the listener you pass in. |
| [`websocket.Connection`](websocket.md) | `connection.use` for a client, `websocket.accept` on a server | The block owns the conversation. Closing it ends the connection for all aliases and senders. Cancellation releases the socket. A `Sender` kept after the block returns `.err(.closed)`. |
| [`sqlite.SqliteDb`, `sqlite.SqliteReader`, `mysql.MySqlConn` and `postgres.PostgresConn`](sql-and-redis.md) | `db.use` for an owned connection, `sql.withTransaction` for a transaction | A transaction attempts rollback on error. Tasks that share a connection take turns. A cancelled statement closes a MySQL or PostgreSQL connection. SQLite rolls back the transaction and stays open, unless `db.use` was cancelled. Closing a connection alone does not commit a transaction. |
| `sqlite.SqlitePool`, `mysql.MySqlPool`, `postgres.PostgresPool`, their read pools, `sql.SqlPool` and `connections.Pool` | Pass the driver pool to a query. [Driver authors](writing-a-driver.md) can use `pool.withConnection`. | A query borrows a connection and releases its permit. `withRows` keeps the connection until its block ends. If none comes free within the limit, it returns `.busy`. Pool shutdown closes idle connections and refuses new work. |
| `redis.RedisConn` and `redis.RedisPool` | `conn.use` for an owned connection. Call pool methods or `pool.withConnection` for a loan. | Leave borrowed connections open. They return an error after the block. The pool discards an interrupted exchange and a connection whose state a caller changed. `pool.close()` shuts down the whole pool. |
| [`connections.Driver`](writing-a-driver.md) | `Pool.of(driver, limit: 8)` | The pool calls `open`, `close` and the checks. `close` can run twice for one connection. |
| [`sql.RowReply`](writing-a-driver.md) | `sql.readRows` for a connection, `sql.lendRows` for a pool | A driver implements it. The library calls `finish` once when the block of `withRows` returns. After a cancellation it closes the connection instead. |
| `connections.Link` | `link.use`, or `link.close()` for one that a `Pool` or a long-lived client owns | `link.request` gives tasks turns and closes the connection unless the whole reply was read. `link.hold` gives it to one block, and `link.lend` to one loan of a pool. |
| `pubsub.Channels`, in every pool that [listens](listening.md) | `pool.withMessages` | The first block opens the connection, and the end of the last one closes it, also after a cancellation. A custom transport then stays open until the next block or until the pool closes. `pool.close()` ends every loop with `.closed`. |
| `connections.WireStream`, `connections.WireListener` and `connections.MemoryListener` | `.use` | The block closes the owned endpoint. `wire.exchange` keeps a successful connection for reuse and discards it on cancellation. |
| `io.MemoryPipe`, also available as `connections.MemoryPipe`, and `io.MemoryQueue` | `pipe.use` or `queue.use` | A memory stream or listener handles this internally. When the producer stops, the reader can drain the last bytes before it sees end of stream. |

**Custom transports.** An `io.ByteStream` can wrap user code. A cancellation hook cannot
safely run an arbitrary `close` callback. If the adapter wraps a socket
that must close immediately, create the adapter inside `socket.use`.
The socket owner then handles cancellation even if the callback cannot run.

### Tasks and borrowed state

| Resource | Usual call | What happens at the end |
| --- | --- | --- |
| [`Mutex`, `Semaphore` and `Atomic`](sync.md) | `withLock`, `sync.withLocks`, `withPermit` or `withIncrement` | The helper releases the lock, returns the permit or balances the counter, including on cancellation. |
| [`Scope` and `Service`](tasks.md) | `par let` or `withScope` | The parent drains its children and scoped service owners. `Cancellation.cancel()` requests a stop. |
| [Stream traversal](streams.md) | `for` or `withCursor` | The traversal owner stops and drains producers. Breaking an inner loop over an existing cursor leaves it ready to resume. `Feeder` lets you call `close()` to deliberately stop new work. |
| Task context and signal handlers | `tasks.Scoped.withValue` and `process.withSignalCancel` | The previous binding returns and the signal registration ends. |
| [Logging and tracing](observability.md) | `withLoggedOperation`, `withSpan` or `withFallibleSpan` | The library balances its activity counters and restores context. |
| [`mem.BytePool` and `mem.SecretBytes`](binary-and-bignum.md#wipe-a-secret-from-memory) | `pool.withBuffer` or a local secret owner | A returned buffer goes back to the pool. Cancellation releases the local buffer without recycling it. A secret buffer is overwritten when its last reference goes away. Call `wipe()` to do it earlier. |

### Calls that produce a result

Calling `finish()` on a `TextDecoder` checks any trailing input. On an
`encoding.CsvParser` it can return the final row. Use `finish()` on a
`Hasher` to get its integer hash and `finalize()` on a `hash.Sha256Writer`
to get the digest. Call these when you need the result. Final release cannot
return a value or report a decoding failure to you.
