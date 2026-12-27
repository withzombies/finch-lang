# Filesystem, Tempfiles, Watching & Processes (`fs`, `tempfile`, `watch`, `process`)

[API reference](../api/index.md) · [`fs`](../api/fs.md) · [`tempfile`](../api/tempfile.md) · [`watch`](../api/watch.md)

Try renaming a file in memory. The contents follow the new name and the
original path disappears.

```finch
import fs

func main() -> Result<Void, fs.FsError> {
    let files = fs.MemFs.empty()
    files.writeString("draft.txt", "Ready")?
    files.move(from: "draft.txt", to: "report.txt")?
    precondition(!files.exists("draft.txt"))
    precondition(files.readString("report.txt")? == "Ready")
    return .ok(())
}
```

Finch models host OS interaction through **injectable `Send` traits** (`ReadableFiles`, `FileSystem`, `FileWatcher`, `ProcessRunner`) paired with real OS backends (`OsFs`, `KqueueWatcher`, `OsProcessRunner`) and deterministic in-memory test doubles (`MemFs`, `MockWatcher`, `MockProcessRunner`).

---

## Filesystem Operations (`import fs`)

| Type / Function | Description |
| :--- | :--- |
| `ReadableFiles: Send` | [Everything that only reads](#reading-from-any-store): files, folders and metadata. |
| `FileSystem: ReadableFiles` | The same with writes, atomic writes, new folders, rename, copy and removal. |
| `OsFs` & `MemFs` | Real POSIX filesystem backend (`OsFs`) and thread-safe `Mutex`-backed in-memory filesystem (`MemFs.empty()` / `MemFs.withFiles(...)`). |
| Top-level `fs.*` helpers | Delegate directly to `OsFs.default()`: `readString`, `readBytes`, `writeString`, `writeBytes`, `atomicWriteString`, `atomicWriteBytes`, `createDirAll`, `exists`, `removeAll`, `listDir`, `tempDir`, `walk`, `glob`. |
| `globMatch(pattern:path:)`, `globIn`, `walkIn` | O(P×S) DP glob matcher supporting `*`, `?`, `**`, and `[a-z]`/`[!abc]` classes, plus recursive directory traversal. |
| `FsError`, `EntryKind`, `Metadata`, `DirEntry` | Typed filesystem errors and entry metadata (`isFile()`, `isDir()`, `isSymlink()`, `isReadonly()`). |

```finch
import fs

func writeConfig<F: fs.FileSystem>(_ storage: F, path: String, body: String) -> Result<String, fs.FsError> {
    storage.writeString(path, body)?
    return storage.readString(path)
}

func main() {
    let files = fs.MemFs.empty()
    precondition(writeConfig(files, path: "config", body: "port=8080") == .ok("port=8080"))
    precondition(files.metadata("missing/settings").ok()?.exists == .some(false))
    guard case .err(.notDirectory(_)) = files.metadata("config/settings") else {
        precondition(false)
        return
    }
}
```

Use `metadata` when you need to distinguish a missing path from an
invalid one. Both `OsFs` and `MemFs` return `exists == false` for a
missing directory. In the example, `config` exists as a file, so looking
up a child of it returns `.notDirectory`. The convenience method
`exists` returns `false` in both cases.

### Reading from any store

A function that changes nothing takes `fs.ReadableFiles`. It then works with the disk, a
`MemFs`, an open [`fs.Root`](#writing-below-a-directory) and the files that a
[program carries](../modules-and-workspaces.md#files-in-the-program). `walkIn`, `walkEntriesIn` and
`globIn` take it too:

```finch
import fs

func pages<F: fs.ReadableFiles>(_ files: F) -> Result<[String], fs.FsError> {
    fs.globIn(files, root: ".", pattern: "**/*.html")
}

func main() -> Result<Void, fs.FsError> {
    let memory = fs.MemFs.empty()
    memory.createDirAll("/site/birds")?
    memory.writeString("/site/birds/wren.html", "<p>Wren")?
    let site = memory.openRoot("/site")?
    precondition(pages(site)? == ["birds/wren.html"])
    precondition(site.isDir("birds") && (site.metadata("birds/wren.html")?).size == 7)
    return .ok(())
}
```

**Reject** a function that writes with it:

```finch,compile_fail
import fs

func note<F: fs.ReadableFiles>(_ files: F) -> Result<Void, fs.FsError> {
    files.writeString("note", "hello")
}
```

A store of your own needs `readBytes`, `readDir` and `metadata`. The trait has the rest,
such as `readString`, `exists` and `isFile`. If your store has links and `metadata` follows
them, implement `symlinkMetadata` too, so that a walk never goes through a link.

`openRoot` is in the small trait `fs.RootOpener`, which `OsFs` and `MemFs` have. Ask for
`F: fs.FileSystem & fs.RootOpener` if you use both. `diskUsage(_:)` is a method of `OsFs` alone.

### Copying a directory and moving it

Use `copyFile` to replace one file. It returns the number of bytes
copied. Two names for the same file, including hard links, produce an
error before any truncation. Use `copyTree` for a complete directory
under a fresh name.

```finch
import fs

func main() -> Result<Void, fs.FsError> {
    let files = fs.MemFs.empty()
    files.createDirAll("/reports/raw")?
    files.createDirAll("/reports/.cache")?
    files.writeString("/reports/may.csv", "12345")?
    files.writeString("/reports/raw/day.csv", "12345678")?
    files.writeString("/reports/.cache/index", "temp")?

    let stats = files.copyTree(from: "/reports", to: "/backup", ignoring: [".cache"])?
    precondition(stats.files == 2 && stats.directories == 1 && stats.bytes == 13)
    precondition(!files.exists("/backup/.cache"))
    files.move(from: "/backup", to: "/published")?
    precondition(files.readString("/published/raw/day.csv")? == "12345678")
    return .ok(())
}
```

The destination parent must exist. Patterns match a single name at
every level. A slash in an exclusion is an error. The directory count
excludes the root. A copy includes empty directories and hidden files.
The disk backend creates private directories and owner-readable and
writable files, subject to the process mask. It preserves owner execute
permission. Hard links become independent files. File owners, timestamps,
extended attributes, ACLs and sparse layouts are outside the copy contract.

**Reject** `fs.copyTree(from: "reports", to: "reports/old")`. The copy
would include itself. Finch checks the identities of the destination's
ancestors, including aliases. It refuses links and special files in the
source tree. The disk backend stages a sibling directory and publishes
the complete tree with one exclusive rename. If a competitor claims
the name, that file wins. A crash can leave a staging directory.

| Operation | Existing destination | Different volumes |
| --- | --- | --- |
| `fs.rename(from:to:)` | OS replacement rules apply | Fails |
| `fs.move(from:to:)` | Fails, including a dangling link | Returns `.crossDevice` |
| `fs.move(from:to:acrossVolumes: .copyThenRemove)` | Fails | Copies, publishes, then removes recorded source entries |

Use `.copyThenRemove` only for finished data under your control. When
`.sourceCleanupFailed(source, destination, detail)` is returned, the
destination is complete and part or all of the source remains. Inspect
both before retrying. A filesystem that cannot implement an exclusive
rename can return `.unsupported`.

`fs.diskUsage(path)` reads the volume containing an existing path.
`totalBytes` is capacity, `freeBytes` includes reserved space and
`availableBytes` estimates how much this caller can use. `MemFs` has
no volume and reports `.unsupported`.

### Walking and searching

`walkEntries` reads a directory when you first ask for an entry. It
visits siblings in name order, depth first. Ignored directories are
skipped before descent. A symlink is an entry, never a branch. An
unreadable directory yields one final error. Stop early to avoid
opening the rest of the tree.

```finch
import fs

func firstSource<F: fs.FileSystem>(_ files: F, under root: String) -> Result<String?, fs.FsError> {
    for item in fs.walkEntriesIn(files, root, ignoring: ["target", ".git"]) {
        let entry = item?
        if entry.isFile() && entry.name.hasSuffix(".finch") {
            return .ok(.some(entry.path))
        }
    }
    return .ok(nil)
}

func main() -> Result<Void, fs.FsError> {
    let files = fs.MemFs.empty()
    files.createDirAll("src/target")?
    files.writeString("src/target/ignored.finch", "")?
    files.writeString("src/z.finch", "")?
    precondition(firstSource(files, under: "src")? == .some("/src/z.finch"))
    precondition(fs.globIn(files, root: "src", pattern: "*.finch")? == ["/src/z.finch"])
    return .ok(())
}
```

Call `.iter()` on a walk to keep your position between loops. Use
`walk` to collect everything or `glob` to collect sorted matches. A
relative pattern matches relative to the search root. The returned
names keep the spelling supplied by the filesystem. `?` consumes one
UTF-8 byte, `*` stays within a component and `**/` can cross zero or
more directories.

### Writing below a directory

An `fs.Root` holds an open directory. Share it among workers and pass
each worker a relative name. On disk Finch resolves each component
against a held directory descriptor. In memory it follows the same
directory across renames. This is how the [web archiver](../projects/website-archiver.md)
handles page names derived from URLs.

```finch
import fs

func main() -> Result<Void, fs.FsError> {
    let files = fs.MemFs.empty()
    files.createDir("/archive")?
    let output = files.openRoot("/archive")?
    output.atomicWriteString("pages/index.html", "Hello", createParents: true)?
    precondition(output.readString("pages/index.html")? == "Hello")
    let token = output.fileToken("pages/index.html")?
    var count = 0
    output.readChunks("pages/index.html", matching: .some(token)) { chunk in
        count += chunk.count
        return .ok(())
    }?
    precondition(count == 5)
    precondition(output.atomicWriteString("pages/../other", "bad").isErr)
    precondition(!files.exists("/archive/other"))
    return .ok(())
}
```

The files that a [program carries with it](../modules-and-workspaces.md#files-in-the-program) are an
`fs.Root` as well, which can only be read.

For a disk directory, use `fs.openRoot(path)`. `readDir(".")` lists
the root. `readBytes`, `readString`, `metadata`, `createDirAll`, `createNewBytes`,
`atomicWriteBytes` and `atomicWriteString` accept names below it. File
writes create parents only when `createParents: true` is present.
`createNewBytes` fails on a collision. Each atomic write replaces one
file. For multiple chunks use [`io.withWriter`](io.md#opening-and-publishing-files).
For explicit publication, `root.stageFile(name)` returns a task-local
`PendingFile`. Call `write(_:)` for each chunk, then `finish()` to
publish or `discard()` to clean up. Use `abandon()` in an exit action
to cover cancellation.

To hand a file below the root to several tasks, or to
[`http.Answer.file`](tls-and-http.md#sending-a-file), use
`root.openFile(name)`. It returns the same [`SharedFile`](io.md#iosharedfile) as `io.SharedFile.open`.
No part of the name can be a link or lead out of the folder, so the
name may come from a request:

```finch
import fs
import io
import tempfile

func firstLine(_ songs: fs.Root, _ name: String) -> String? {
    guard let song = songs.openFile(name).ok() else { return nil }
    let line = song.reader(at: 0).andThen { reader in reader.readLine() }
    return line.ok()
}

func main() -> Result<Void, fs.FsError> {
    tempfile.withTempDir { dir in
        fs.writeString(dir.childPath("secret"), "key")?
        fs.createDir(dir.childPath("songs"))?
        let songs = fs.openRoot(dir.childPath("songs"))?
        songs.atomicWriteString("wren.txt", "trill\n")?
        precondition(firstLine(songs, "wren.txt") == .some("trill"))
        precondition(firstLine(songs, "../secret") == nil)
        return .ok(())
    }
}
```

`file.metadata()` gives the size and the time of the last change of this open
file, even if another file has its name by now. A program that reads it needs
`import io`, because the readers belong there. A `MemFs` has no open files, so
`openFile` returns `.unsupported` there. Use `io.MemoryFile(bytes: root.readBytes(name)?)` for
an [`io.RandomAccess`](io.md#iorandomaccess) in such tests.

A root follows no link, so `metadata` describes the link itself, and `isFile` is `false` for it.

Use `root.readChunks(name) { chunk in … }` to process a large regular
file in nonempty chunks of at most 16 KiB. An empty file makes no calls.
Returning an error stops the traversal and closes the input. With
`matching: .some(token)`, Finch checks the opened file before handing
the first chunk to the callback. If another writer replaces the path,
the reader continues on the original file. Coordinate in-place writes
separately, since they can still change its contents.

A staged writer's `fileToken()` identifies the file before publication.
After a successful rename, `root.fileToken(name)` reports the same
token. Appending to a log, truncating it with `writeString` or copying
data into it with `copyFile` keeps that token even as the contents
change. Publishing a replacement with `atomicWriteString` changes the
token. Both `OsFs` and `MemFs` follow these rules.

Pass `matching: .some(token)` to `root.removeFile(name, matching:)`
to check it before removing a file. A different token means a
replacement has taken the name. Tokens can eventually be recycled.
For recovery after an interruption, verify the contents too. On disk
the check and unlink are separate operations. Use a trusted directory
and coordinate competing writers.

**Reject** absolute names, empty components, `.` or `..` components,
NULs, file names ending in `/` and traversal through symbolic links.
An open root remains usable if renamed. Choose a trusted starting
directory. Hard links and mounted filesystems can still expose shared
content. For archive extraction, start in a fresh private directory.

### Publishing a directory

A reader should see a complete report or no report at all. Stage a
private directory under an existing parent and fill it in a `use` block.
A successful return publishes the tree in one exclusive rename. A write
error or cancellation discards unpublished work. If someone else takes
the destination name first, `use` returns the rename error and leaves
their file alone. Several tasks can fill the directory.

```finch
import fs

func main() -> Result<Void, fs.FsError> {
    let files = fs.MemFs.empty()
    let base = files.openRoot("/")?
    let pending = base.stageDirectory("report")?
    pending.use { work in
        work.atomicWriteString("data/row", "12", createParents: true)?
        precondition(!files.exists("/report"))
        return .ok(())
    }?
    precondition(base.readString("report/data/row")? == "12")
    return .ok(())
}
```

Use the staging root only inside the block and join any children before
returning. `MemFs` publishes all entries under one lock.

### Publishing a file

Use [`io.withWriter`](io.md#opening-and-publishing-files) to stream bytes
to a path. When you already have a pending file, `file.use` does the same
finish or discard work. Here the producer fails after the first chunk.
The previous version stays visible.

```finch
import fs

func main() -> Result<Void, fs.FsError> {
    let files = fs.MemFs.withFiles([("/status", "ready")])?
    let base = files.openRoot("/")?
    let update = base.stageFile("status", replace: true)?
    let result: Result<Void, fs.FsError> = update.use { file in
        file.write("wait".utf8.toArray())?
        return .err(.io("producer stopped"))
    }
    precondition(result.isErr && update.isClosed())
    precondition(base.readString("status")? == "ready")
    return .ok(())
}
```

Only staged output and `.atomicReplace` protect a previous version.
Direct `.createNew`, `.append` and `.truncate` writes can leave bytes
behind. Both `use` methods accept `mapError:` for a different error type.
For a coordinated multi-file commit you can still explicitly `finish`
or `discard` a file inside the block. Check the result of that decision.
The block never repeats it. On a body error the original error wins.
To report a rollback failure as well, check `discard()` yourself.

---

## Secure Temporary Files & Directories (`import tempfile`)

`TempFile` and `TempDir` automatically remove their entries on final
release. Use `withTempFile` or `withTempDir` for a fixed lifetime. If you
already have the object, call `file.use { … }` or `dir.use { … }`. Save
a file with `persist(to:)` or keep the directory with `keep()`. Use
`cleanup()` when you need to handle a removal error. Several tasks can use
one file or directory. It is removed once. A write during `persist(to:)`
reaches the new place, and a write after `cleanup()` returns `.notFound`.

| API | Description |
| :--- | :--- |
| `TempFile.create(...)` / `withTempFile` | Creates a `0o600` temp file; `.persist(to:)` atomically moves and disarms cleanup. |
| `TempDir.create(...)` / `withTempDir` | Creates a `0o700` temp directory with `.childPath(_:)` and `.keep()` to disarm recursive removal. |

```finch
import fs
import tempfile

func main() -> Result<Void, fs.FsError> {
    let folder = tempfile.TempDir.create(prefix: "finch-doc-")?
    let note = folder.use { dir in
        let path = dir.childPath("note.txt")
        fs.writeString(path, "hello")?
        return fs.readString(path)
    }?
    precondition(note == "hello")
    precondition(!fs.exists(folder.path()))
    return .ok(())
}
```

---

## File Watching (`import watch`)

If a file changes between reads, a new OS watch opened at the second read
would miss it. `withSubscription` registers the paths **before** it calls
your closure. One registration stays open until the closure finishes,
including while your code is busy elsewhere. Success, error and task
cancellation all close the subscription. A watcher that hands you a
registration through `openSubscription` lets you call `subscription.use`
for the same lifetime. `close()` is safe to repeat. Tasks that share a
subscription poll in turn, and each batch goes to one of them. Open one
subscription per task if every task needs every change.

```finch
import fs
import tempfile
import time
import watch

func main() -> Result<Void, fs.FsError> {
    return tempfile.withTempDir(prefix: "finch-watch-") { dir in
        let file = dir.childPath("notes.txt")
        fs.write(file, "first\n")?
        return watch.withSubscription([file], capacity: 64) { changes in
            // Registration is already active, even before the first poll.
            fs.append(file, "next\n")?
            let events = changes.poll(timeout: time.Duration.seconds(1))?
            for event in events {
                if event.kind == .rescan {
                    print("Re-read all watched paths")
                    print(fs.readString(file)?)
                } else {
                    print(f"{event.kind} {event.path}")
                }
            }
            return .ok(())
        }
    }
}
```

The append happens before the poll. The returned batch can include several
events for the same change. A zero timeout checks what is ready now. A
positive timeout waits up to that many milliseconds and an empty batch
means nothing arrived. Use `capacity:` to bound each batch to 1 through
65,536 events. The default is 1,024. If the OS loses events or the batch
overflows, you get a single `.rescan` with an empty path. Read the current
state of all watched paths before trusting later updates.

For a loop, `watch.batches` opens a registration for each traversal.
Each iteration gives you a `Result<[WatchEvent], fs.FsError>`. If opening
or polling fails, you get the error once and that traversal ends. A `break`
or early return releases the loop's cursor.

```finch
import fs
import time
import watch

func waitForChange(_ directory: String) -> Result<Void, fs.FsError> {
    for batch in watch.batches([directory], pollInterval: time.Duration.milliseconds(250)) {
        let events = batch?
        if !events.isEmpty { break }
    }
    return .ok(())
}
```

Watch a containing directory when editors replace a file by renaming a
temporary file over it. A watch on the original file follows that file's
identity. macOS uses `kqueue` and Linux uses `inotify`. Both can combine
notifications. Treat an event as a reason to read the current state.
In a test, `watch.MockWatcher(testing.Answers.inTurn([.ok([event]), .ok([])]))` answers each poll with the next batch.

---

## Responding to signals

`process.withSignalCancel` listens for signals sent to this process during
a call. On the first matching signal the runtime cancels the supplied
`tasks.Cancellation` token. The application decides which work to stop and
which work to drain. The runtime removes the listener when the call exits.
Overlapping calls have independent tokens.

```finch
import http
import process

func run(_ router: http.Router) -> Result<Void, process.SignalError<http.HttpError>> {
    return process.withSignalCancel([.interrupt, .terminate]) { stop in
        let server = http.Server.bind("127.0.0.1:8080", maxInFlight: 64)?
        return server.serve(router, until: stop)
    }
}
# func main() {}
```

The server stops accepting new requests on Control-C or `SIGTERM`.
An empty list or an unsupported signal such as `.kill` returns
`.err(.registration(error))` before the body runs. A failing body returns
`.err(.operation(error))`. User code runs on ordinary tasks, including
during shutdown. The [website archiver](../projects/website-archiver.md)
uses this boundary to drain files and report any final database error.

## Running a child process

Use [Programs, pipes and command text](process.md) for `process.runText`,
`shlex`, explicit shell scripts, pipelines and interactive children.
