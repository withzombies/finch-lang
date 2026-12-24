# RFC — Files, directories and filesystem operations in Finch

**Status** — Implemented. Read the [filesystem guide](../../../guide/src/stdlib/fs-and-process.md)
and [byte I/O guide](../../../guide/src/stdlib/io.md) for current behavior.
The comparisons below use `1a4f209` as the original baseline.
See [paths](paths.md) for manipulating names and [processes](processes.md)
for running a program in a particular directory.

## What a backup should look like

*Proposed.* Copy a directory of reports to a fresh backup. Skip a cache
wherever it occurs. Print how much data was actually copied.

```finch,ignore
import fs

func main() -> Result<Void, fs.FsError> {
    fs.createDirAll("backups")?
    let copied = fs.copyTree(from: "reports", to: "backups/may", ignoring: [".cache"])?
    print(f"{copied.files} files, {copied.bytes} bytes")
    return .ok(())
}
```

Given `reports/may.csv` (5 bytes), `reports/raw/day.csv` (8 bytes)
and `reports/.cache/index`, this prints `2 files, 13 bytes`. You get
`backups/may/may.csv` and `backups/may/raw/day.csv`. A second run fails
with `.alreadyExists` and leaves the first backup alone.

Keep `fs` as the place for whole files and directories, `io` for open
handles and `tempfile` for temporary storage. The first work is fixing
[two bugs in existing operations](#fix-these-first). Then add
[tree copies and moves](#copying-and-moving), [incremental traversal](#searching-a-large-tree),
[scoped binary I/O](#working-with-an-open-file) and
[restricted directories](#writing-under-one-directory).

## What works today

*Today.* This version backs up just the CSV files immediately inside
one folder. Run it anywhere. It creates and removes its own test data.

```finch
import fs
import io
import tempfile

func main() -> Result<Void, fs.FsError> {
    let folder = tempfile.withTempDir(prefix: "finch-report-", body: { dir in
        let source = dir.childPath("reports")
        let backup = dir.childPath("copies")
        fs.createDirAll(source)?
        fs.createDirAll(backup)?
        fs.atomicWriteString(io.joinPath(source, "may.csv"), "id\n1\n")?

        for file in fs.glob(root: source, pattern: "*.csv")? {
            guard let name = io.fileName(file) else { continue }
            let saved = io.joinPath(backup, name)
            let bytes = fs.copyFile(from: file, to: saved)?
            print(f"{name} {bytes}")
        }

        precondition(fs.readString(dir.childPath("copies/may.csv"))? == "id\n1\n")
        return .ok(dir.path())
    })?
    precondition(!fs.exists(folder))
    return .ok(())
}
```

It prints `may.csv 5`. There are five UTF-8 bytes including two line
breaks. The last assertion runs after the temporary directory is gone.

| Job | Existing Finch call | Detail worth knowing |
| --- | --- | --- |
| Read a small file | `fs.readString(file)` or `fs.readBytes(file)` | Text requires valid UTF-8. Both read the entire file. |
| Create, replace or extend | `fs.createNewBytes`, `fs.writeString`, `fs.append` | Creation fails on a collision. Writing truncates. Appending preserves the old contents. Byte variants exist. |
| Publish a new version | `fs.atomicWriteString` or `fs.atomicWriteBytes` | Write a sibling temporary file, then rename it. |
| Make a directory | `fs.createDir` or `fs.createDirAll` | The second creates missing parents and tolerates an existing directory. |
| Inspect | `fs.metadata`, `fs.symlinkMetadata`, `fs.readLink`, `fs.canonicalize` | The first follows a final link. The second describes the link itself. |
| Find names | `fs.readDir`, `fs.walk`, `fs.glob` | One sorted level, a whole tree or matching paths. All three collect arrays. |
| Remove | `fs.removeFile`, `fs.removeDir`, `fs.removeDirAll`, `fs.removeAll` | A file or link, an empty folder, a tree, or either kind of entry. |
| Work with a handle | `io.withFile`, `file.reader()` | The file has a shared position within one task. A reader has its own position starting at zero. |
| Test without a disk | `fs.MemFs.empty()`, `fs.walkIn`, `fs.globIn` | Use the same [`FileSystem` operations](../../../stdlib/fs/fs.finch) against injected storage. |

Prefer `metadata` when the difference between absence and a permissions
error matters. An absent path reports `.ok` with `exists == false`.
[`exists`, `isFile` and `isDir`](../../../stdlib/fs/fs.finch)
also return false on errors. To claim a filename, create it exclusively.
Checking `exists` first gives someone else time to create it.

## Fix these first

### A copy must never empty its source

I wrote `Hello` to a disposable file and ran `copyFile` with three
pairs of names. Both native builds on macOS gave these results.

| Destination | Result today | Source afterwards |
| --- | --- | --- |
| Same OS path | `.ok(0)` | Empty |
| Symlink pointing to that OS file | `.ok(0)` | Empty |
| Same `MemFs` file via another spelling | `.ok(5)` | `Hello` |

[The OS backend](../../../crates/finch-rt/src/batteries_sys/fs_rt.rs)
uses [Rust’s `fs::copy`](https://doc.rust-lang.org/std/fs/fn.copy.html).
[`MemFs`](../../../stdlib/fs/fs.finch) already has the source
bytes when it replaces the destination. [Python raises `SameFileError`](https://docs.python.org/3/library/shutil.html#shutil.SameFileError).

**Reject** the same file with `.invalidInput` before changing a byte.
Open the source, open the destination **without truncating**, compare
the device and inode of the two open files, and only then truncate
and copy through those handles. Two hard links can have different
names and still identify one file. Use the backend’s own identity in
memory. Preserve the byte count and existing overwrite behavior for
distinct regular files. Add a test for each row and a hard link.

### A relative search should find the same entries

With `archive/pages/index.html` in `MemFs`, searching for `pages/*.html`
under `archive` returns zero matches. Under `/archive` it returns one.
[`globIn`](../../../stdlib/fs/fs.finch) subtracts a string prefix
from an entry whose spelling can differ from the root.

Carry the relative components down the traversal from the first child.
Match a relative pattern against those components joined by `/`. Keep
returning the backend’s entry path. Retain the current absolute pattern
behavior. Test the [runnable example](standard-library-gaps.md#paths-and-directory-searches)
with both roots, `.`, `/`, a trailing slash and a similarly named sibling.

## Lessons from other libraries

| Design precedent | Decision for Finch |
| --- | --- |
| [Python `shutil.copytree`](https://docs.python.org/3/library/shutil.html#shutil.copytree) supports exclusions and a fresh destination by default. [Go `CopyFS`](https://pkg.go.dev/os#CopyFS) protects existing files. | Start with fresh destinations. A merge needs a conflict rule for each existing entry. |
| [Kotlin `copyToRecursively`](https://kotlinlang.org/api/core/kotlin-stdlib/kotlin.io.path/copy-to-recursively.html) makes link handling explicit and warns about partial copies. | Specify exactly which entries can be copied and what remains on failure. |
| [Python `move`](https://docs.python.org/3/library/shutil.html#shutil.move) can copy across volumes and treats an existing directory specially. | Keep the convenience of a move. Always interpret `to:` as the exact final name. Make a lossy cross-volume transfer opt-in. |
| [Dart `Directory.list`](https://api.dart.dev/dart-io/Directory/list.html) streams entries and has a switch for links. | Support early exit and prune directories before descending. Never follow a link encountered during a walk. |
| [Rust `OpenOptions`](https://doc.rust-lang.org/std/fs/struct.OpenOptions.html#method.create_new) supports exclusive creation in one operation. | Give each opening mode a single meaning. Use the OS to decide who wins concurrent creation. |
| [Go `os.Root`](https://pkg.go.dev/os#Root) ties operations to a directory handle and permits links that stay inside. | Pass a shareable root to archive writers. Begin with a stricter rule that rejects all links below it. |

## Copying and moving

### A few calls with precise meanings

| Call | On success | If the destination exists |
| --- | --- | --- |
| `fs.copyFile(from: a, to: b)`, existing | `Int` bytes copied. The source stays. | Overwrite a distinct file. Reject aliases as described above. |
| `fs.copyTree(from: a, to: b)` | `CopyStats` with `files`, `directories` and `bytes`. | Fail. Never merge or overwrite. |
| `fs.rename(from: a, to: b)`, existing | `Void`. One OS rename. | Follow the platform’s rename rules, including replacement where allowed. |
| `fs.move(from: a, to: b)` | `Void`. Rename to a fresh exact name. | Fail, including a dangling link. |
| `fs.diskUsage(_ path: String)` | `DiskUsage` with `totalBytes`, `freeBytes` and `availableBytes`. | Reads an existing path to select its volume. |

All return `Result<…, fs.FsError>`. Use `availableBytes` for the
space available to the caller. `freeBytes` also includes space the
OS reserves. The reading is a snapshot. A later write can still run
out of space. This is a volume query like [`shutil.disk_usage`](https://docs.python.org/3/library/shutil.html#shutil.disk_usage).
To measure a folder, walk its entries and add file sizes.

### What gets copied?

`copyTree` takes a directory and an optional `ignoring: [String] = []`.
Match each pattern with [`fs.globMatch`](../../../stdlib/fs/fs.finch)
against a single entry name at every level. Reject a pattern containing
`/`. Skip a matching directory before opening it. Include empty folders
and dotfiles by default. The directory count excludes the root.

Start with ordinary files and directories. Reject a source symlink,
including a dangling link or a link at the root, and reject devices,
sockets and named pipes. Check entry types again when opening them.
Copy hard-linked files as independent files. Count their logical bytes
each time. Create private output with owner read/write for files and
owner read/write/search for directories, subject to the process mask.
Preserve owner execute on executable files. Document that this copies
contents. Ownership, timestamps, ACLs, extended attributes, sparse
layout and hard-link relationships are outside this contract.

**Reject** `fs.copyTree(from: "reports", to: "reports/old")` before
creating anything. Walk the destination parent’s actual ancestry by
directory identity so alternate spellings cannot cause the copy to
include itself. Require an existing parent. Use `createDirAll` when
the caller wants to make it.

Copy into a private sibling of the destination using bounded chunks.
Publish only after the last file closes cleanly. The final rename must
fail if another writer claimed the destination. Use a native exclusive
rename such as [Linux `RENAME_NOREPLACE`](https://man7.org/linux/man-pages/man2/rename.2.html)
or [Darwin `RENAME_EXCL`](https://github.com/apple-oss-distributions/xnu/blob/main/bsd/sys/stdio.h).
Return `.unsupported` if the backend cannot guarantee this. On error or
cancellation before publication, remove only the staging tree created
by this operation. Include the failed relative path and any leftover
staging name in the diagnostic. A crash can leave a staging directory.

### Crossing a volume boundary

The [current rename](../../../crates/finch-rt/src/batteries_sys/fs_rt.rs)
can fail across filesystems. Keep that behavior. A new `move` offers
no-replacement semantics and one explicit fallback.

*Proposed.* The caller owns a finished export and accepts a content
copy if the volumes differ.

```finch,ignore
import fs

func deliver(_ source: String, to destination: String) -> Result<Void, fs.FsError> {
    return fs.move(from: source, to: destination, acrossVolumes: .copyThenRemove)
}
```

1. Try the exclusive rename. Only a native cross-device error permits
   fallback. The default `acrossVolumes: .fail` reports `.crossDevice`.
   Permission errors and existing names pass through.
2. With `.copyThenRemove`, copy the regular file or tree under the
   rules above. Only use this mode for stable input under the caller’s
   control. There is no multi-volume transaction or live snapshot.
3. Publish the destination before removing the source. Before publication
   the source is intact. After publication keep the destination even if
   cleanup fails. Remove only recorded entries, bottom up. Check identity
   and abort if the tree has changed. Never recursively delete new arrivals.
4. Add `.sourceCleanupFailed(source, destination, detail)` for a
   published copy with some source entries left behind. On cancellation
   after publication, stop deleting and leave the destination in place.
   A retry must inspect both paths. Do not run a second blind move.

Use typed error cases for `crossDevice`, `unsupported` and cleanup
failure in both the wrapper and the runtime. Keep OS error codes until
classification. Matching the words in an OS message is unreliable.

## Searching a large tree

[`fs.walk`](../../../stdlib/fs/fs.finch) collects every entry before
the caller can inspect the first one. [`fs.glob`](../../../stdlib/fs/fs.finch)
also builds that full list. Keep both convenient array results. Add
`fs.walkEntries` for a caller that only needs the first hit.

*Proposed.* Stop at the first Finch source outside the build tree.

```finch,ignore
import fs

func firstSource(_ root: String) -> Result<String?, fs.FsError> {
    for result in fs.walkEntries(root, ignoring: ["target", ".git"]) {
        let entry = result?
        if entry.isFile() && entry.name.hasSuffix(".finch") {
            return .ok(.some(entry.path))
        }
    }
    return .ok(nil)
}
```

Return a pull-based `Iterable` of `Result<fs.DirEntry, fs.FsError>`.
Open on the first pull. Visit sorted siblings depth first, parent before
children, omitting the starting directory. Report links as entries.
A directory read failure produces one error item and ends the walk.
Never turn an unreadable directory into an empty one.

Keep pending siblings for active ancestors. A very wide directory still
costs memory to sort. Avoid storing every visited entry. A new traversal
reads the filesystem again. A [saved cursor](cursors.md) resumes where
it stopped. A loop that owns its traversal releases pending resources on
`break`, `return`, `?` or cancellation. Reuse this traversal for `walk`,
`glob` and the injected variants. Preserve `glob`’s final global sort.

## Working with an open file

Use `fs.readString` for a config file. For a multi-gigabyte download,
let the program decide how much to hold at a time. Follow the
[byte I/O proposal](standard-library-gaps.md#a-source-only-has-to-read-and-a-sink-only-has-to-write).

*Proposed.* Copy at most 50 MB. This example is useful when the caller
wants to enforce a limit during the read. Ordinary copies use `copyFile`.

```finch,ignore
import io

func saveSmallFile(_ source: String, to destination: String) -> Result<Int, IOError> {
    return io.withReader(source) { input in
        let limited = io.limitReader(input, maxBytes: 50_000_000)
        return io.withWriter(destination, mode: .atomicReplace) { output in
            return io.pumpBytes(from: limited, to: output)
        }
    }
}
```

Exactly 50,000,000 bytes followed by EOF succeeds. One more byte
returns `.limitExceeded`. An earlier destination stays intact.

- `io.withReader` opens read-only and gives the body a task-local
  `io.Reader` starting at zero. Add `ByteReader.read(_:)` by forwarding
  to [`readBytes(maxBytes:)`](../../../guide/src/stdlib/io.md#ioreader).
  Allow short reads. An empty successful read means EOF.
- `io.withWriter` gives the body a task-local `io.FileWriter` implementing
  `ByteWriter`. This avoids a type-only overload of `io.File.writeAll`,
  which already takes a `String`. Both helpers return the body’s
  `Result<T, IOError>` or an open, write or finish error.
- `.createNew` is the default. It fails on a collision. `.truncate`
  replaces contents immediately. `.append` writes at the end on each
  OS write. All three can leave partial output on failure. `.atomicReplace`
  publishes a sibling temporary file only after the body succeeds and
  finishing succeeds. Keep the existing `io.withFile` for callers that
  need a read/write handle.

Flush, finish and publish in ordinary task code, where failure can be
reported. A second cleanup problem must preserve the initial failure.
Close handles on every exit. A retained alias sees `.closed` afterwards.
**Reject at compile time** capturing the writer in two child tasks.
Give each task its own writer if they have separate files.

Atomic replacement means readers see the old or new complete file.
Persistence across power loss is a different guarantee. For example,
[Linux documents a separate parent directory sync](https://man7.org/linux/man-pages/man2/fsync.2.html)
for the new directory entry. Leave a configurable durability policy
for a separate decision.

**Later step, accepted on 24 December 2026 (question 59).** An `io.File` stays on one task because all its
users share one position. A type without a position lets several tasks share a file that is open
for reading. Each reader has its own position. `Answer.file` takes it too, so a server opens a film once for all its
clients. `io.File` stays as it is.

## Writing under one directory

The web archiver currently [joins a name onto its output directory](../../../examples/web_archiver/src/crawler.finch),
[creates parents and writes two files in parallel](../../../examples/web_archiver/src/crawler.finch).
The URL chooses part of the name. Make the output directory a value
that can be handed to workers.

*Proposed.* The startup code opens `archive` once. The worker receives
a relative name. It no longer needs a cache just to create parents.

```finch,ignore
import fs

func savePage(_ root: fs.Root, name: String, bytes: [UInt8]) -> Result<Void, fs.FsError> {
    return root.atomicWriteBytes(name, bytes, createParents: true)
}

func main() -> Result<Void, fs.FsError> {
    fs.createDirAll("archive")?
    let root = fs.openRoot("archive")?
    return savePage(root, name: "pages/index.html", bytes: "Hello".utf8.toArray())
}
```

`fs.Root` is a `Send` handle to an opened directory. Copies share its
lifetime. Hold the handle alive until each in-flight operation finishes.
Release the directory descriptor on final release. Each worker opens
its own files. Keep the archiver’s parallel writes for the page and
its optional `.gz` sidecar. Publishing one file does not publish both
as a pair.

Start with `readBytes`, `readString`, `readDir`, `createDirAll`,
`createNewBytes`, `atomicWriteBytes` and `atomicWriteString`. The write
calls take `createParents: Bool = false`. All names are relative to the
open directory. Keep the original spelling until validation.

| Input below the root | Required behavior |
| --- | --- |
| `pages/index.html` | Use the child `pages`. Create it only if requested. |
| `/tmp/page` or `a/../page` | Reject the absolute path or any parent component, even if it would cancel out. |
| `""`, `a//b`, `./page`, a NUL or a trailing slash on a file | Reject malformed input with `.invalidInput`. Use `readDir(".")` for the root itself. |
| `pages` is a link or `index.html` is a link | Refuse traversal and reject an observed link at the destination. Never write through a link. |
| A different worker creates the same parent | Continue only if it is a real directory. An exclusive create still has just one winner. |

[Go’s rooted filesystem design](https://go.dev/blog/osroot) explains
why checking a path and reopening it by name can race with a rename.
Resolve one component at a time from held directory descriptors with
no link following. Use handle-relative creation and rename in the
resolved parent. On Linux, consider [`openat2` resolution flags](https://man7.org/linux/man-pages/man2/openat2.2.html).
A last-moment link swap may cause a replacement to replace the link
itself. It must never redirect the write to the link target.

The caller chooses a trusted starting directory. This rule constrains
name resolution. It cannot make an existing hard-linked file private,
exclude mounted filesystems or revoke access to an already opened
directory that another program moves. Use fresh private directories
for [archive extraction](standard-library-gaps.md#tar-and-zip).

## Implementation and tests

See [the copy and watch checks](../../kani-regressions.md#files-and-directories)
for the properties that need real files as well as bounded proofs.

1. Fix alias copies and relative globs in both backends. Test them
   in debug and release on macOS and Linux. Keep the current
   [guide](../../../guide/src/stdlib/fs-and-process.md) accurate during rollout.
2. Add separate backend capabilities for opening roots and exclusive
   publication. `fs.openRoot` delegates to `OsFs`. `files.openRoot`
   gives tests a `MemFs` equivalent. A custom `FileSystem` cannot
   implement these guarantees by concatenating strings. Use `.unsupported`
   for unavailable operations, including volume stats in memory.
3. Implement the new traversal, byte handles and copy operations in
   layers. Keep blocking disk calls off scheduler workers. Keep
   potentially long cleanup, such as removing a staging tree, out of
   `Drop` and `onExit`. Have the enclosing operation finish it before
   returning. Reuse the [watch proposal](standard-library-gaps.md#keep-a-watch-open-between-reads)
   for live changes.
4. Inject read, write, close, rename and cleanup failures. Test a full
   disk, a missing parent, a file used as a parent, invalid UTF-8
   [directory entries](../../../crates/finch-rt/src/batteries_sys/fs_rt.rs),
   link swaps, duplicate creators, cancellation in each move phase
   and a consumer stopping after one entry. Verify the original data,
   what remains visible, and open descriptor counts after each case.
   Simulate cross-device errors as well as running a real two-volume test.
